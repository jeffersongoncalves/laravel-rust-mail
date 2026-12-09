//! `POST /webhooks/mail/{provider}`: SES (SNS), SendGrid, Postmark, Mailgun and Resend events
//! (PHP `WebhookController` + `Webhooks\*Handler`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use laravel::axum::body::to_bytes;
use laravel::axum::http::HeaderMap;
use laravel::http::client::PendingRequest;
use laravel::http::{Json, Request, Response};
use laravel::time::Timestamp;
use laravel_rust_webhook_signatures::{Provider, Webhook, WebhookSignatures};
use ring::signature;
use serde_json::{Map, Value, json};
use x509_cert::Certificate;
use x509_cert::der::DecodePem;

use crate::models::{MailLog, TrackingEventType, TrackingProvider};
use crate::tracking::{EventDetails, record};
use crate::{MailConfig, config};

const MAX_BODY: usize = 10 * 1024 * 1024;

fn reply(status: u16, message: &str) -> Response {
    Response::new(Json(json!({ "message": message }))).with_status(status)
}

fn enabled(cfg: &MailConfig, provider: &str) -> bool {
    match provider {
        "ses" => cfg.ses_enabled,
        "sendgrid" => cfg.sendgrid_enabled,
        "postmark" => cfg.postmark_enabled,
        "mailgun" => cfg.mailgun_enabled,
        "resend" => cfg.resend_enabled,
        _ => false,
    }
}

/// The webhook route. `503` when `tracking_enabled` is off, `404` for a provider that isn't
/// enabled, `403` when the signature doesn't hold, otherwise `200 {"message":"OK"}`.
///
/// # Errors
///
/// When recording an event fails.
pub async fn webhook(request: Request) -> laravel::Result<Response> {
    let provider = request.route("provider").unwrap_or_default().to_owned();
    let cfg = config();
    if !cfg.tracking_enabled {
        return Ok(reply(503, "Tracking disabled"));
    }
    if !enabled(&cfg, &provider) {
        return Ok(reply(404, "Provider not enabled"));
    }
    let (parts, body) = request.into_http().into_parts();
    let body = to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| laravel::abort(413))?;
    let payload = parse(&body);
    if !validate(&cfg, &provider, &parts.headers, &body, &payload).await {
        return Ok(reply(403, "Invalid signature"));
    }
    handle(&provider, &parts.headers, payload).await?;
    Ok(reply(200, "OK"))
}

/// `$request->all()`: the JSON body, else a form.
fn parse(body: &[u8]) -> Value {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return value;
    }
    let map: Map<String, Value> = url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
        .collect();
    Value::Object(map)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
}

/// Whether the request is signed by `provider`. Each provider only checks when its secret (or,
/// for SES, `ses_verify_signature`) is configured, like the PHP handlers.
pub async fn validate(
    cfg: &MailConfig,
    provider: &str,
    headers: &HeaderMap,
    body: &[u8],
    payload: &Value,
) -> bool {
    let webhook = Webhook { headers, body };
    let shared = |secret: Option<&String>, kind: Provider| {
        let secret = secret.filter(|s| !s.is_empty()).cloned();
        async move {
            match secret {
                Some(secret) => {
                    WebhookSignatures::default()
                        .verify_with(kind, webhook, &secret)
                        .await
                }
                None => true,
            }
        }
    };
    match provider {
        "ses" => {
            payload.get("Type").is_some()
                && (!cfg.ses_verify_signature || verify_sns(payload).await)
        }
        "sendgrid" => {
            let key = cfg
                .sendgrid_verification_key
                .as_ref()
                .or(cfg.sendgrid_signing_secret.as_ref());
            shared(key, Provider::Sendgrid).await
        }
        "mailgun" => shared(cfg.mailgun_signing_key.as_ref(), Provider::Mailgun).await,
        "resend" => shared(cfg.resend_signing_secret.as_ref(), Provider::Resend).await,
        "postmark" => postmark_auth(cfg, headers),
        _ => false,
    }
}

/// Postmark's HTTP basic auth: open when neither username nor password is set.
fn postmark_auth(cfg: &MailConfig, headers: &HeaderMap) -> bool {
    let username = cfg.postmark_username.clone().unwrap_or_default();
    let password = cfg.postmark_password.clone().unwrap_or_default();
    if username.is_empty() && password.is_empty() {
        return true;
    }
    let Some((user, pass)) = header(headers, "authorization")
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|v| BASE64.decode(v.trim()).ok())
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|v| v.split_once(':').map(|(u, p)| (u.to_owned(), p.to_owned())))
    else {
        return false;
    };
    same(user.as_bytes(), username.as_bytes()) & same(pass.as_bytes(), password.as_bytes())
}

/// Constant-time equality (PHP `hash_equals`).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `https://sns.<region>.amazonaws.com[.cn]` only.
#[must_use]
pub fn is_valid_cert_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let region = host
        .strip_prefix("sns.")
        .and_then(|h| {
            h.strip_suffix(".amazonaws.com")
                .or_else(|| h.strip_suffix(".amazonaws.com.cn"))
        })
        .unwrap_or_default();
    parsed.scheme() == "https"
        && !region.is_empty()
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The string SNS signs, field by field in the documented order.
#[must_use]
pub fn canonical_message(payload: &Value) -> Option<String> {
    let fields: &[&str] = match payload.get("Type")?.as_str()? {
        "Notification" if payload.get("Subject").is_some() => &[
            "Message",
            "MessageId",
            "Subject",
            "Timestamp",
            "TopicArn",
            "Type",
        ],
        "Notification" => &["Message", "MessageId", "Timestamp", "TopicArn", "Type"],
        "SubscriptionConfirmation" | "UnsubscribeConfirmation" => &[
            "Message",
            "MessageId",
            "SubscribeURL",
            "Timestamp",
            "Token",
            "TopicArn",
            "Type",
        ],
        _ => return None,
    };
    fields.iter().try_fold(String::new(), |mut out, field| {
        out.push_str(&format!("{field}\n{}\n", payload.get(*field)?.as_str()?));
        Some(out)
    })
}

/// SNS signature check, kept local as in PHP: no topic pin and no age limit (the shared
/// verifier needs a TopicArn and rejects messages older than an hour).
async fn verify_sns(payload: &Value) -> bool {
    let text = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    let required = [
        "Type",
        "Signature",
        "SignatureVersion",
        "SigningCertURL",
        "MessageId",
        "Timestamp",
    ];
    if required.iter().any(|field| text(field).is_none()) {
        return false;
    }
    let (Some(cert_url), Some(signature), Some(version)) = (
        text("SigningCertURL"),
        text("Signature"),
        text("SignatureVersion"),
    ) else {
        return false;
    };
    if !is_valid_cert_url(cert_url) {
        return false;
    }
    let (Some(canonical), Ok(signature)) = (canonical_message(payload), BASE64.decode(signature))
    else {
        return false;
    };
    // ponytail: certificate fetched per message; cache it by URL if SNS volume is high.
    let Ok(response) = PendingRequest::new().get(cert_url).send().await else {
        return false;
    };
    if response.failed() {
        return false;
    }
    let Ok(certificate) = Certificate::from_pem(response.text().as_bytes()) else {
        return false;
    };
    let key = certificate
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .raw_bytes();
    let algorithm = if version == "2" {
        &signature::RSA_PKCS1_2048_8192_SHA256
    } else {
        &signature::RSA_PKCS1_2048_8192_SHA1_FOR_LEGACY_USE_ONLY
    };
    signature::UnparsedPublicKey::new(algorithm, key)
        .verify(canonical.as_bytes(), &signature)
        .is_ok()
}

fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(value, |v, key| v.get(key))?.as_str()
}

fn string_at(value: &Value, path: &[&str]) -> Option<String> {
    let v = path
        .iter()
        .try_fold(value, |v, key| match key.parse::<usize>() {
            Ok(i) if v.is_array() => v.get(i),
            _ => v.get(key),
        })?;
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_time(text: Option<String>) -> Option<Timestamp> {
    let text = text?;
    text.parse::<Timestamp>().ok().or_else(|| {
        laravel::time::civil::DateTime::strptime("%Y-%m-%d %H:%M:%S", &text)
            .ok()?
            .in_tz("UTC")
            .ok()
            .map(|z| z.timestamp())
    })
}

fn from_unix(value: Option<&Value>) -> Option<Timestamp> {
    let seconds = value?.as_f64().or_else(|| value?.as_str()?.parse().ok())?;
    #[expect(clippy::cast_possible_truncation, reason = "unix seconds fit in i64")]
    Timestamp::from_millisecond((seconds * 1000.0) as i64).ok()
}

async fn find(message_id: &str, wrapped: String) -> laravel::Result<Option<MailLog>> {
    if let Some(log) = MailLog::first_where(MailLog::provider_message_id.eq(message_id)).await? {
        return Ok(Some(log));
    }
    MailLog::first_where(MailLog::provider_message_id.eq(wrapped)).await
}

async fn handle(provider: &str, headers: &HeaderMap, payload: Value) -> laravel::Result<()> {
    match provider {
        "ses" => ses(payload).await,
        "sendgrid" => {
            let events = match payload {
                Value::Array(events) => events,
                other => vec![other],
            };
            for event in events {
                sendgrid(event).await?;
            }
            Ok(())
        }
        "postmark" => postmark(payload).await,
        "mailgun" => mailgun(payload).await,
        "resend" => resend(payload, header(headers, "svix-id").map(str::to_owned)).await,
        _ => Ok(()),
    }
}

async fn ses(payload: Value) -> laravel::Result<()> {
    match str_at(&payload, &["Type"]) {
        Some("SubscriptionConfirmation") => {
            if let Some(url) = str_at(&payload, &["SubscribeURL"]) {
                // PHP `rescue()`: a failed confirmation is ignored.
                let _ = PendingRequest::new().get(url).send().await;
            }
            return Ok(());
        }
        Some("Notification") => {}
        _ => return Ok(()),
    }
    let message: Value = str_at(&payload, &["Message"])
        .and_then(|m| serde_json::from_str(m).ok())
        .unwrap_or_else(|| json!({}));
    let notification =
        str_at(&message, &["notificationType"]).or_else(|| str_at(&message, &["eventType"]));
    let Some(message_id) = str_at(&message, &["mail", "messageId"]) else {
        return Ok(());
    };
    let Some(mut log) = find(message_id, format!("<{message_id}>")).await? else {
        return Ok(());
    };
    let kind = match notification {
        Some("Delivery") => TrackingEventType::Delivered,
        Some("Bounce") => TrackingEventType::Bounced,
        Some("Complaint") => TrackingEventType::Complained,
        Some("Open") => TrackingEventType::Opened,
        Some("Click") => TrackingEventType::Clicked,
        Some("DeliveryDelay") => TrackingEventType::Deferred,
        _ => return Ok(()),
    };
    let recipient = match notification {
        Some("Delivery") => string_at(&message, &["delivery", "recipients", "0"]),
        Some("Bounce") => string_at(
            &message,
            &["bounce", "bouncedRecipients", "0", "emailAddress"],
        ),
        Some("Complaint") => string_at(
            &message,
            &["complaint", "complainedRecipients", "0", "emailAddress"],
        ),
        Some("Open") => string_at(&message, &["open", "recipients", "0"]),
        Some("Click") => string_at(&message, &["click", "recipients", "0"]),
        _ => None,
    };
    let bounce_type = (notification == Some("Bounce")).then(|| {
        format!(
            "{}/{}",
            str_at(&message, &["bounce", "bounceType"]).unwrap_or("Undetermined"),
            str_at(&message, &["bounce", "bounceSubType"]).unwrap_or("Undetermined"),
        )
    });
    let details = EventDetails {
        recipient,
        bounce_type,
        occurred_at: parse_time(string_at(&message, &["mail", "timestamp"])),
        provider_event_id: string_at(&payload, &["MessageId"]),
        payload: message,
        url: None,
    };
    record(&mut log, kind, TrackingProvider::Ses, details)
        .await
        .map(drop)
}

async fn sendgrid(event: Value) -> laravel::Result<()> {
    let Some(message_id) = str_at(&event, &["sg_message_id"]) else {
        return Ok(());
    };
    // `sg_message_id` carries a filter suffix after the first dot.
    let message_id = message_id.split('.').next().unwrap_or_default();
    let Some(mut log) = find(message_id, format!("<{message_id}>")).await? else {
        return Ok(());
    };
    let kind = match str_at(&event, &["event"]) {
        Some("delivered") => TrackingEventType::Delivered,
        Some("bounce" | "dropped") => TrackingEventType::Bounced,
        Some("spamreport") => TrackingEventType::Complained,
        Some("open") => TrackingEventType::Opened,
        Some("click") => TrackingEventType::Clicked,
        Some("deferred") => TrackingEventType::Deferred,
        _ => return Ok(()),
    };
    let details = EventDetails {
        recipient: string_at(&event, &["email"]),
        url: string_at(&event, &["url"]),
        bounce_type: string_at(&event, &["type"]),
        occurred_at: from_unix(event.get("timestamp")),
        provider_event_id: string_at(&event, &["sg_event_id"]),
        payload: event,
    };
    record(&mut log, kind, TrackingProvider::SendGrid, details)
        .await
        .map(drop)
}

async fn postmark(payload: Value) -> laravel::Result<()> {
    let record_type = str_at(&payload, &["RecordType"]).map(str::to_owned);
    let Some(message_id) = string_at(&payload, &["MessageID"]) else {
        return Ok(());
    };
    let Some(mut log) = find(&message_id, format!("<{message_id}@>")).await? else {
        return Ok(());
    };
    let (kind, time_field) = match record_type.as_deref() {
        Some("Delivery") => (TrackingEventType::Delivered, "DeliveredAt"),
        Some("Bounce") => (TrackingEventType::Bounced, "BouncedAt"),
        Some("SpamComplaint") => (TrackingEventType::Complained, "BouncedAt"),
        Some("Open") => (TrackingEventType::Opened, "ReceivedAt"),
        Some("Click") => (TrackingEventType::Clicked, "ReceivedAt"),
        _ => return Ok(()),
    };
    let bounce_type = (record_type.as_deref() == Some("Bounce")).then(|| {
        format!(
            "{}/{}",
            string_at(&payload, &["Type"]).unwrap_or_else(|| "Unknown".into()),
            string_at(&payload, &["TypeCode"]).unwrap_or_else(|| "0".into()),
        )
    });
    let details = EventDetails {
        recipient: string_at(&payload, &["Recipient"]).or_else(|| string_at(&payload, &["Email"])),
        url: string_at(&payload, &["OriginalLink"]),
        bounce_type,
        occurred_at: parse_time(string_at(&payload, &[time_field])),
        provider_event_id: Some(format!("{message_id}-{}", record_type.unwrap_or_default())),
        payload,
    };
    record(&mut log, kind, TrackingProvider::Postmark, details)
        .await
        .map(drop)
}

async fn mailgun(payload: Value) -> laravel::Result<()> {
    let data = payload.get("event-data").cloned().unwrap_or(payload);
    let event = str_at(&data, &["event"]).map(str::to_owned);
    let Some(message_id) = string_at(&data, &["message", "headers", "message-id"])
        .or_else(|| string_at(&data, &["message-id"]))
    else {
        return Ok(());
    };
    let Some(mut log) = find(&message_id, format!("<{message_id}>")).await? else {
        return Ok(());
    };
    let kind = match event.as_deref() {
        Some("delivered") => TrackingEventType::Delivered,
        Some("failed" | "rejected") => TrackingEventType::Bounced,
        Some("complained") => TrackingEventType::Complained,
        Some("opened") => TrackingEventType::Opened,
        Some("clicked") => TrackingEventType::Clicked,
        _ => return Ok(()),
    };
    let bounce_type = (event.as_deref() == Some("failed")).then(|| {
        format!(
            "{}/{}",
            str_at(&data, &["severity"]).unwrap_or("permanent"),
            str_at(&data, &["reason"]).unwrap_or("unknown"),
        )
    });
    let details = EventDetails {
        recipient: string_at(&data, &["recipient"]),
        url: string_at(&data, &["url"]),
        bounce_type,
        occurred_at: from_unix(data.get("timestamp")),
        provider_event_id: string_at(&data, &["id"]),
        payload: data,
    };
    record(&mut log, kind, TrackingProvider::Mailgun, details)
        .await
        .map(drop)
}

async fn resend(payload: Value, svix_id: Option<String>) -> laravel::Result<()> {
    let kind_name = str_at(&payload, &["type"]).map(str::to_owned);
    let data = payload.get("data").cloned().unwrap_or_else(|| json!({}));
    let Some(email_id) = string_at(&data, &["email_id"]) else {
        return Ok(());
    };
    let Some(mut log) = find(&email_id, format!("<{email_id}>")).await? else {
        return Ok(());
    };
    let kind = match kind_name.as_deref() {
        Some("email.delivered") => TrackingEventType::Delivered,
        Some("email.bounced") => TrackingEventType::Bounced,
        Some("email.complained") => TrackingEventType::Complained,
        Some("email.opened") => TrackingEventType::Opened,
        Some("email.clicked") => TrackingEventType::Clicked,
        Some("email.delivery_delayed") => TrackingEventType::Deferred,
        _ => return Ok(()),
    };
    let bounce_type = (kind_name.as_deref() == Some("email.bounced"))
        .then(|| string_at(&data, &["bounce_type"]).unwrap_or_else(|| "unknown".into()));
    let details = EventDetails {
        recipient: string_at(&data, &["to", "0"]),
        url: string_at(&data, &["click", "link"]),
        bounce_type,
        occurred_at: parse_time(string_at(&data, &["created_at"])),
        provider_event_id: svix_id,
        payload: data,
    };
    record(&mut log, kind, TrackingProvider::Resend, details)
        .await
        .map(drop)
}
