//! The five tables, their enums and the template versioning.

use std::collections::BTreeMap;

use laravel::db::Json;
use laravel::event::Event;
use laravel::model::{Created, Updated, create, model};
use laravel::str::Uuid;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::translations::Translations;
use crate::{config, render};

macro_rules! string_enum {
    ($(#[$doc:meta])* $name:ident { $($variant:ident = $value:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, laravel::Enum)]
        pub enum $name {
            $(#[serde(rename = $value)] $variant,)+
        }

        impl $name {
            /// The value stored in the database.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value,)+ }
            }

            /// The variant stored as `value`.
            #[must_use]
            pub fn parse(value: &str) -> Option<Self> {
                match value { $($value => Some(Self::$variant),)+ _ => None }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

string_enum!(
    /// `mail_logs.status`.
    MailStatus { Pending = "pending", Sent = "sent", Delivered = "delivered", Bounced = "bounced", Complained = "complained", Failed = "failed" }
);
string_enum!(
    /// `mail_suppressions.reason`.
    SuppressionReason { HardBounce = "hard_bounce", Complaint = "complaint", Manual = "manual" }
);
string_enum!(
    /// `mail_tracking_events.type`.
    TrackingEventType { Delivered = "delivered", Bounced = "bounced", Opened = "opened", Clicked = "clicked", Complained = "complained", Deferred = "deferred" }
);
string_enum!(
    /// `mail_tracking_events.provider`.
    TrackingProvider { Ses = "ses", SendGrid = "sendgrid", Postmark = "postmark", Mailgun = "mailgun", Resend = "resend", Pixel = "pixel" }
);

/// One address of `from`/`to`/`cc`/`bcc`/`reply_to`, stored as `{"email": .., "name": ..}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAddress {
    pub email: String,
    #[serde(default)]
    pub name: String,
}

/// An attachment recorded on a log: name, type, size and, when files are stored, `disk`/`path`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggedAttachment {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub size: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<String>,
}

/// A template variable: `{"name": "user", "type": "string", "example": "Ann"}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TemplateVariable {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub example: Value,
}

/// A sent email (`mail_logs`).
#[model(table = "mail_logs")]
pub struct MailLog {
    pub id: Uuid,
    pub mailer: Option<String>,
    pub subject: Option<String>,
    pub from: Option<Json<Vec<MailAddress>>>,
    pub to: Option<Json<Vec<MailAddress>>>,
    pub cc: Option<Json<Vec<MailAddress>>>,
    pub bcc: Option<Json<Vec<MailAddress>>>,
    pub reply_to: Option<Json<Vec<MailAddress>>>,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    pub headers: Option<Json<BTreeMap<String, String>>>,
    pub attachments: Option<Json<Vec<LoggedAttachment>>>,
    pub metadata: Option<Json<Map<String, Value>>>,
    /// Campaign tags (when `campaigns_enabled`).
    pub tags: Option<Json<Vec<String>>>,
    #[default]
    pub status: MailStatus,
    pub provider_message_id: Option<String>,
    pub mailable_type: Option<String>,
    pub mailable_id: Option<Uuid>,
    pub mail_template_id: Option<Uuid>,
    pub tenant_id: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl MailLog {
    /// The log with this provider message id, also tried as `<id>`.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn find_by_provider_message_id(id: &str) -> laravel::Result<Option<Self>> {
        if let Some(log) = Self::first_where(Self::provider_message_id.eq(id)).await? {
            return Ok(Some(log));
        }
        Self::first_where(Self::provider_message_id.eq(format!("<{id}>"))).await
    }

    /// Logs of one model (PHP `HasMailLogs::mailLogs()`), newest first.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn for_mailable(kind: &str, id: Uuid) -> laravel::Result<Vec<Self>> {
        Self::query()
            .filter(Self::mailable_type.eq(kind) & Self::mailable_id.eq(id))
            .order_by(Self::created_at.desc())
            .get()
            .await
    }

    /// The template the email was rendered from.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn template(&self) -> laravel::Result<Option<MailTemplate>> {
        match self.mail_template_id {
            Some(id) => MailTemplate::find(id).await,
            None => Ok(None),
        }
    }

    /// Its tracking events, oldest first.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn tracking_events(&self) -> laravel::Result<Vec<MailTrackingEvent>> {
        MailTrackingEvent::query()
            .filter(MailTrackingEvent::mail_log_id.eq(self.id))
            .order_by(MailTrackingEvent::created_at.asc())
            .get()
            .await
    }

    /// A metadata value.
    #[must_use]
    pub fn meta(&self, key: &str) -> Option<&Value> {
        self.metadata.as_ref().and_then(|m| m.0.get(key))
    }

    /// Signed (unless `preview_signed_urls` is off) preview URL, `None` when previews are off.
    ///
    /// # Errors
    ///
    /// When the URL can't be generated (no `APP_KEY`).
    pub fn preview_url(&self) -> laravel::Result<Option<String>> {
        crate::preview::url_for(crate::preview::show_mail_log, self.id)
    }
}

/// A translatable template (`mail_templates`); creating or changing its content records a version.
#[model(table = "mail_templates")]
pub struct MailTemplate {
    pub id: Uuid,
    pub key: String,
    pub name: String,
    pub mailable_class: Option<String>,
    pub subject: Translations,
    pub html_body: Translations,
    pub text_body: Option<Translations>,
    pub variables: Option<Json<Vec<TemplateVariable>>>,
    /// A layout with `{!! $slot !!}` where the body goes.
    pub layout: Option<String>,
    pub tenant_id: Option<String>,
    #[default]
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl MailTemplate {
    /// The active template with this key.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn find_active(key: &str) -> laravel::Result<Option<Self>> {
        Self::first_where(Self::key.eq(key) & Self::is_active.eq(true)).await
    }

    fn locale(locale: Option<&str>) -> String {
        locale.map_or_else(|| config().locale, str::to_owned)
    }

    /// The subject in `locale` (default `APP_LOCALE`), falling back to `APP_FALLBACK_LOCALE`,
    /// then to any locale, then `""`.
    #[must_use]
    pub fn subject_for(&self, locale: Option<&str>) -> String {
        self.subject
            .translate(&Self::locale(locale))
            .unwrap_or_default()
            .to_owned()
    }

    /// The HTML body in `locale`, with the same fallback.
    #[must_use]
    pub fn html_body_for(&self, locale: Option<&str>) -> String {
        self.html_body
            .translate(&Self::locale(locale))
            .unwrap_or_default()
            .to_owned()
    }

    /// The text body in `locale`, with the same fallback.
    #[must_use]
    pub fn text_body_for(&self, locale: Option<&str>) -> String {
        self.text_body
            .as_ref()
            .and_then(|t| t.translate(&Self::locale(locale)))
            .unwrap_or_default()
            .to_owned()
    }

    /// The variables' examples, by name.
    #[must_use]
    pub fn example_data(&self) -> Map<String, Value> {
        self.variables
            .iter()
            .flat_map(|v| v.0.iter())
            .map(|v| (v.name.clone(), v.example.clone()))
            .collect()
    }

    /// Its versions, oldest first.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn versions(&self) -> laravel::Result<Vec<MailTemplateVersion>> {
        MailTemplateVersion::query()
            .filter(MailTemplateVersion::mail_template_id.eq(self.id))
            .order_by(MailTemplateVersion::version_number.asc())
            .get()
            .await
    }

    /// The logs of emails rendered from it.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn logs(&self) -> laravel::Result<Vec<MailLog>> {
        MailLog::query()
            .filter(MailLog::mail_template_id.eq(self.id))
            .get()
            .await
    }

    /// Render it with `data` over the variables' examples (PHP `PreviewTemplateAction`).
    ///
    /// # Errors
    ///
    /// When the CSS can't be inlined.
    pub fn preview(
        &self,
        data: &Map<String, Value>,
        locale: Option<&str>,
    ) -> laravel::Result<render::Preview> {
        render::preview(self, data, locale)
    }

    /// Signed (unless `preview_signed_urls` is off) preview URL, `None` when previews are off.
    ///
    /// # Errors
    ///
    /// When the URL can't be generated (no `APP_KEY`).
    pub fn preview_url(&self) -> laravel::Result<Option<String>> {
        crate::preview::url_for(crate::preview::show_template, self.id)
    }

    /// Snapshot the content as the next version (PHP `MailTemplateObserver`).
    ///
    /// # Errors
    ///
    /// When a query fails.
    pub async fn create_version(
        &self,
        change_note: Option<&str>,
    ) -> laravel::Result<MailTemplateVersion> {
        let latest: Option<i32> = MailTemplateVersion::query()
            .filter(MailTemplateVersion::mail_template_id.eq(self.id))
            .max(MailTemplateVersion::version_number)
            .await?;
        create!(MailTemplateVersion {
            mail_template_id: self.id,
            subject: self.subject.clone(),
            html_body: self.html_body.clone(),
            text_body: self.text_body.clone(),
            change_note: change_note.map(str::to_owned),
            author: None,
            version_number: latest.unwrap_or(0) + 1,
        })
        .await
    }
}

/// `Created<MailTemplate>` listener: "Initial version".
pub(crate) async fn template_created(event: Event<Created<MailTemplate>>) -> laravel::Result<()> {
    event
        .model
        .create_version(Some("Initial version"))
        .await
        .map(drop)
}

/// `Updated<MailTemplate>` listener: a version when subject or a body changed.
pub(crate) async fn template_updated(event: Event<Updated<MailTemplate>>) -> laravel::Result<()> {
    let changes = &event.changes;
    if changes.has(MailTemplate::subject)
        || changes.has(MailTemplate::html_body)
        || changes.has(MailTemplate::text_body)
    {
        event.model.create_version(None).await?;
    }
    Ok(())
}

/// A content snapshot of a template (`mail_template_versions`).
#[model(table = "mail_template_versions")]
pub struct MailTemplateVersion {
    pub id: Uuid,
    pub mail_template_id: Uuid,
    pub subject: Translations,
    pub html_body: Translations,
    pub text_body: Option<Translations>,
    pub change_note: Option<String>,
    pub author: Option<String>,
    pub version_number: i32,
    pub created_at: Timestamp,
}

/// A delivery/bounce/open/click... event (`mail_tracking_events`).
#[model(table = "mail_tracking_events")]
pub struct MailTrackingEvent {
    pub id: Uuid,
    pub mail_log_id: Uuid,
    #[column("type")]
    pub kind: TrackingEventType,
    pub provider: TrackingProvider,
    pub provider_event_id: Option<String>,
    pub payload: Option<Json<Value>>,
    pub recipient: Option<String>,
    pub url: Option<String>,
    pub bounce_type: Option<String>,
    pub occurred_at: Option<Timestamp>,
    pub created_at: Timestamp,
}

impl MailTrackingEvent {
    /// Whether the bounce type reads as permanent (`Permanent*`, `permanent*` or `hard`).
    #[must_use]
    pub fn is_hard_bounce(&self) -> bool {
        is_hard_bounce(self.bounce_type.as_deref().unwrap_or_default())
    }
}

pub(crate) fn is_hard_bounce(bounce_type: &str) -> bool {
    bounce_type.starts_with("Permanent")
        || bounce_type.starts_with("permanent")
        || bounce_type == "hard"
}

/// An address that is not sent to (`mail_suppressions`).
#[model(table = "mail_suppressions")]
pub struct MailSuppression {
    pub id: Uuid,
    pub email: String,
    pub reason: SuppressionReason,
    pub provider: Option<String>,
    pub mail_log_id: Option<Uuid>,
    pub suppressed_at: Timestamp,
    pub tenant_id: Option<String>,
}

impl MailSuppression {
    /// Add an address by hand (`SuppressionReason::Manual`); an existing row is kept.
    ///
    /// # Errors
    ///
    /// When the write fails.
    pub async fn suppress(email: &str, tenant_id: Option<&str>) -> laravel::Result<Self> {
        let lookup = match tenant_id {
            Some(tenant) => Self::email.eq(email) & Self::tenant_id.eq(tenant),
            None => Self::email.eq(email) & Self::tenant_id.is_null(),
        };
        if let Some(row) = Self::first_where(lookup).await? {
            return Ok(row);
        }
        create!(MailSuppression {
            email: email.to_owned(),
            reason: SuppressionReason::Manual,
            provider: None,
            mail_log_id: None,
            suppressed_at: Timestamp::now(),
            tenant_id: tenant_id.map(str::to_owned),
        })
        .await
    }
}
