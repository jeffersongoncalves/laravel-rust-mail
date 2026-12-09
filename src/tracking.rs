//! Open/click tracking (PHP `PixelTracker` + `TrackingController`), the tracking-event recorder,
//! the `Mail*` events and the auto-suppression listener.

use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use laravel::event::Event;
use laravel::http::{Redirect, Request, Response};
use laravel::model::{create, update};
use laravel::str::Uuid;
use laravel::time::Timestamp;
use regex::{Captures, Regex};
use ring::hmac;
use serde_json::{Value, json};

use crate::config;
use crate::models::{
    MailLog, MailStatus, MailSuppression, MailTrackingEvent, SuppressionReason, TrackingEventType,
    TrackingProvider,
};
use crate::render::escape;

// ---- Signing and HTML rewriting ----

fn key() -> String {
    let cfg = config();
    cfg.pixel_signing_key
        .filter(|k| !k.is_empty())
        .or_else(|| laravel::config::config().app.key.clone())
        .unwrap_or_default()
}

/// `hash_hmac('sha256', data, LARAVEL_MAIL_PIXEL_SIGNING_KEY ?? APP_KEY)`, hex.
#[must_use]
pub fn sign(data: &str) -> String {
    hex::encode(
        hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, key().as_bytes()),
            data.as_bytes(),
        )
        .as_ref(),
    )
}

/// Constant-time check of a [`sign`] signature.
#[must_use]
pub fn verify_signature(data: &str, signature: &str) -> bool {
    hex::decode(signature).is_ok_and(|tag| {
        hmac::verify(
            &hmac::Key::new(hmac::HMAC_SHA256, key().as_bytes()),
            data.as_bytes(),
            &tag,
        )
        .is_ok()
    })
}

fn prefix() -> String {
    config().pixel_route_prefix.trim_matches('/').to_owned()
}

/// `{APP_URL}/mail/t/pixel/{id}?sig=..`.
#[must_use]
pub fn pixel_url(mail_log_id: &str) -> String {
    laravel::url::to(&format!(
        "/{}/pixel/{mail_log_id}?sig={}",
        prefix(),
        sign(mail_log_id)
    ))
}

/// `{APP_URL}/mail/t/click/{id}?url=<base64>&sig=..`.
#[must_use]
pub fn click_url(mail_log_id: &str, original: &str) -> String {
    let encoded: String =
        url::form_urlencoded::byte_serialize(BASE64.encode(original).as_bytes()).collect();
    let signature = sign(&format!("{mail_log_id}{original}"));
    laravel::url::to(&format!(
        "/{}/click/{mail_log_id}?url={encoded}&sig={signature}",
        prefix()
    ))
}

/// Add the 1x1 pixel before `</body>` (or at the end).
#[must_use]
pub fn inject_pixel(html: &str, mail_log_id: &str) -> String {
    let tag = format!(
        r#"<img src="{}" width="1" height="1" alt="" style="display:none;width:1px;height:1px;border:0;" />"#,
        escape(&pixel_url(mail_log_id))
    );
    match html.to_ascii_lowercase().find("</body>") {
        Some(at) => format!("{}{tag}{}", &html[..at], &html[at..]),
        None => format!("{html}{tag}"),
    }
}

static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<a\b([^>]*)\bhref\s*=\s*(?:"([^"']+)"|'([^"']+)')"#).expect("valid regex")
});

/// Point every `<a href>` at the click route, except anchors, `mailto:`/`tel:`/`sms:`/
/// `javascript:`/`data:`/`vbscript:` and links already rewritten.
#[must_use]
pub fn rewrite_links(html: &str, mail_log_id: &str) -> String {
    LINK.replace_all(html, |caps: &Captures<'_>| {
        let (quote, url) = match (caps.get(2), caps.get(3)) {
            (Some(url), _) => ('"', url.as_str()),
            (_, Some(url)) => ('\'', url.as_str()),
            _ => unreachable!(),
        };
        if should_skip(url) {
            return caps[0].to_owned();
        }
        format!(
            "<a{}href={quote}{}{quote}",
            &caps[1],
            escape(&click_url(mail_log_id, url))
        )
    })
    .into_owned()
}

fn scheme(url: &str) -> Option<String> {
    let (scheme, _) = url.split_once(':')?;
    let valid = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    valid.then(|| scheme.to_ascii_lowercase())
}

fn should_skip(url: &str) -> bool {
    url.starts_with('#')
        || scheme(url).is_some_and(|s| {
            ["mailto", "tel", "sms", "javascript", "data", "vbscript"].contains(&s.as_str())
        })
        || url.contains(&format!("{}/click/", prefix()))
}

/// Only absolute `http`/`https` URLs (no `//host`), so the click route isn't an open redirect.
#[must_use]
pub fn is_url_safe(url: &str) -> bool {
    !url.starts_with("//") && scheme(url).is_some_and(|s| s == "http" || s == "https")
}

// ---- Events ----

macro_rules! mail_events {
    ($($(#[$doc:meta])* $name:ident),+ $(,)?) => {$(
        $(#[$doc])*
        #[derive(Clone, Debug)]
        pub struct $name {
            pub mail_log: MailLog,
            pub tracking_event: MailTrackingEvent,
        }
    )+};
}

mail_events!(
    /// A provider reported the email delivered.
    MailDelivered,
    /// A provider reported a bounce.
    MailBounced,
    /// The recipient marked it as spam.
    MailComplained,
    /// The tracking pixel loaded or the provider saw an open.
    MailOpened,
    /// A tracked link was clicked.
    MailClicked,
    /// Delivery was delayed.
    MailDeferred,
);

// ---- Recorder ----

/// The optional parts of a tracking event.
#[derive(Clone, Debug, Default)]
pub struct EventDetails {
    pub payload: Value,
    pub recipient: Option<String>,
    pub url: Option<String>,
    pub bounce_type: Option<String>,
    pub occurred_at: Option<Timestamp>,
    pub provider_event_id: Option<String>,
}

/// Record a tracking event once (PHP `TrackingEventRecorder::record`): the same
/// `provider_event_id`, or the same log/type/provider/time, returns the stored one and does
/// nothing else. A new event moves the log to `delivered`/`bounced`/`complained` and dispatches
/// its `Mail*` event. Returns the event and whether it was new.
///
/// # Errors
///
/// When a query or a listener fails.
pub async fn record(
    mail_log: &mut MailLog,
    kind: TrackingEventType,
    provider: TrackingProvider,
    details: EventDetails,
) -> laravel::Result<(MailTrackingEvent, bool)> {
    let existing = match &details.provider_event_id {
        Some(id) => {
            MailTrackingEvent::first_where(MailTrackingEvent::provider_event_id.eq(id)).await?
        }
        None => {
            let same = MailTrackingEvent::mail_log_id.eq(mail_log.id)
                & MailTrackingEvent::kind.eq(kind)
                & MailTrackingEvent::provider.eq(provider);
            let at = match details.occurred_at {
                Some(at) => MailTrackingEvent::occurred_at.eq(at),
                None => MailTrackingEvent::occurred_at.is_null(),
            };
            MailTrackingEvent::first_where(same & at).await?
        }
    };
    if let Some(event) = existing {
        return Ok((event, false));
    }
    let event = create!(MailTrackingEvent {
        mail_log_id: mail_log.id,
        kind,
        provider,
        provider_event_id: details.provider_event_id,
        payload: Some(laravel::db::Json(details.payload)),
        recipient: details.recipient,
        url: details.url,
        bounce_type: details.bounce_type,
        occurred_at: details.occurred_at,
    })
    .await?;

    let status = match kind {
        TrackingEventType::Delivered => Some(MailStatus::Delivered),
        TrackingEventType::Bounced => Some(MailStatus::Bounced),
        TrackingEventType::Complained => Some(MailStatus::Complained),
        _ => None,
    };
    if let Some(status) = status {
        update!(mail_log { status }).await?;
    }

    let (mail_log, tracking_event) = (mail_log.clone(), event.clone());
    match kind {
        TrackingEventType::Delivered => {
            laravel::event::dispatch(MailDelivered {
                mail_log,
                tracking_event,
            })
            .await
        }
        TrackingEventType::Bounced => {
            laravel::event::dispatch(MailBounced {
                mail_log,
                tracking_event,
            })
            .await
        }
        TrackingEventType::Complained => {
            laravel::event::dispatch(MailComplained {
                mail_log,
                tracking_event,
            })
            .await
        }
        TrackingEventType::Opened => {
            laravel::event::dispatch(MailOpened {
                mail_log,
                tracking_event,
            })
            .await
        }
        TrackingEventType::Clicked => {
            laravel::event::dispatch(MailClicked {
                mail_log,
                tracking_event,
            })
            .await
        }
        TrackingEventType::Deferred => {
            laravel::event::dispatch(MailDeferred {
                mail_log,
                tracking_event,
            })
            .await
        }
    }?;
    Ok((event, true))
}

// ---- Auto-suppression (PHP `AddToSuppressionList`) ----

async fn suppress(
    mail_log: &MailLog,
    tracking_event: &MailTrackingEvent,
    reason: SuppressionReason,
) -> laravel::Result<()> {
    let Some(recipient) = tracking_event.recipient.clone().filter(|r| !r.is_empty()) else {
        return Ok(());
    };
    let tenant = if config().tenant_enabled {
        mail_log.tenant_id.clone()
    } else {
        None
    };
    let lookup = match &tenant {
        Some(tenant) => {
            MailSuppression::email.eq(&recipient) & MailSuppression::tenant_id.eq(tenant)
        }
        None => MailSuppression::email.eq(&recipient) & MailSuppression::tenant_id.is_null(),
    };
    if MailSuppression::query().filter(lookup).exists().await? {
        return Ok(());
    }
    create!(MailSuppression {
        email: recipient,
        reason,
        provider: Some(tracking_event.provider.as_str().to_owned()),
        mail_log_id: Some(mail_log.id),
        suppressed_at: Timestamp::now(),
        tenant_id: tenant,
    })
    .await
    .map(drop)
}

pub(crate) async fn suppress_bounce(event: Event<MailBounced>) -> laravel::Result<()> {
    if !config().suppression_enabled
        || !config().auto_suppress_hard_bounces
        || !event.tracking_event.is_hard_bounce()
    {
        return Ok(());
    }
    suppress(
        &event.mail_log,
        &event.tracking_event,
        SuppressionReason::HardBounce,
    )
    .await
}

pub(crate) async fn suppress_complaint(event: Event<MailComplained>) -> laravel::Result<()> {
    if !config().suppression_enabled || !config().auto_suppress_complaints {
        return Ok(());
    }
    suppress(
        &event.mail_log,
        &event.tracking_event,
        SuppressionReason::Complaint,
    )
    .await
}

// ---- Routes ----

const TRANSPARENT_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x01, 0x44, 0x00, 0x3b,
];

fn pixel_response() -> Response {
    Response::new(TRANSPARENT_GIF.to_vec()).with_headers([
        ("content-type", "image/gif"),
        (
            "cache-control",
            "no-store, no-cache, must-revalidate, max-age=0",
        ),
        ("pragma", "no-cache"),
        ("expires", "Thu, 01 Jan 1970 00:00:00 GMT"),
    ])
}

pub(crate) fn query(request: &Request, key: &str) -> Option<String> {
    url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

async fn record_pixel(
    id: &str,
    request: &Request,
    kind: TrackingEventType,
    url: Option<String>,
) -> laravel::Result<()> {
    let Ok(uuid) = id.parse::<Uuid>() else {
        return Ok(());
    };
    let Some(mut log) = MailLog::find(uuid).await? else {
        return Ok(());
    };
    let details = EventDetails {
        payload: json!({ "ip": request.ip().to_string(), "user_agent": request.header("user-agent") }),
        url,
        occurred_at: Some(Timestamp::now()),
        ..EventDetails::default()
    };
    record(&mut log, kind, TrackingProvider::Pixel, details)
        .await
        .map(drop)
}

/// `GET /mail/t/pixel/{id}?sig=`: always the transparent GIF; a valid signature records an open.
///
/// # Errors
///
/// When recording fails.
pub async fn pixel(request: Request) -> laravel::Result<Response> {
    let id = request.route("id").unwrap_or_default().to_owned();
    if config().pixel_open_tracking
        && verify_signature(&id, &query(&request, "sig").unwrap_or_default())
    {
        record_pixel(&id, &request, TrackingEventType::Opened, None).await?;
    }
    Ok(pixel_response())
}

/// `GET /mail/t/click/{id}?url=&sig=`: records a click and redirects (302). `404` when click
/// tracking is off, `400` for a bad or unsafe URL, `403` for a bad signature.
///
/// # Errors
///
/// The statuses above, or when recording fails.
pub async fn click(request: Request) -> laravel::Result<Redirect> {
    let id = request.route("id").unwrap_or_default().to_owned();
    if !config().pixel_click_tracking {
        return Err(laravel::abort(404));
    }
    let (Some(encoded), Some(signature)) = (query(&request, "url"), query(&request, "sig")) else {
        return Err(laravel::abort(403));
    };
    let original = BASE64
        .decode(encoded.as_bytes())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| laravel::abort(400))?;
    if !verify_signature(&format!("{id}{original}"), &signature) {
        return Err(laravel::abort(403));
    }
    if !is_url_safe(&original) {
        return Err(laravel::abort(400));
    }
    record_pixel(
        &id,
        &request,
        TrackingEventType::Clicked,
        Some(original.clone()),
    )
    .await?;
    Ok(Redirect::to(original))
}
