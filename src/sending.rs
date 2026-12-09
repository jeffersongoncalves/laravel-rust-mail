//! The send pipeline (PHP's `MessageSending`/`MessageSent` listeners: `CheckSuppression`,
//! `LogSendingMessage`, `InjectTrackingPixel`, `LogSentMessage`) plus `ResendMailAction`,
//! `RetryFailedMailAction` and the template channel.

use std::collections::BTreeMap;

use laravel::db::Json;
use laravel::mail::{self, Address, Email, Mailable, Message, Recipients};
use laravel::model::{create, update};
use laravel::str::Uuid;
use laravel::time::Timestamp;
use serde_json::{Map, Value};

use crate::config;
use crate::models::{LoggedAttachment, MailAddress, MailLog, MailStatus, MailSuppression};
use crate::render::TemplateMail;
use crate::tracking::{inject_pixel, rewrite_links};

/// What happened to a send.
#[derive(Debug)]
pub enum Delivery {
    /// Sent; the log when `logging_enabled`.
    Sent(Option<Box<MailLog>>),
    /// Not sent: a `To` address is on the suppression list.
    Suppressed,
}

impl Delivery {
    #[must_use]
    pub const fn is_sent(&self) -> bool {
        matches!(self, Self::Sent(_))
    }

    /// The log of a sent email.
    #[must_use]
    pub fn log(self) -> Option<MailLog> {
        match self {
            Self::Sent(log) => log.map(|log| *log),
            Self::Suppressed => None,
        }
    }
}

/// An email waiting for its mailable, like `laravel::mail::PendingMail`, with the extras the log
/// records: the tenant, metadata and the model it belongs to.
#[derive(Debug, Default)]
#[must_use = "an email is sent only by `send`"]
pub struct PendingMail {
    to: Vec<Address>,
    cc: Vec<Address>,
    bcc: Vec<Address>,
    mailer: Option<String>,
    tenant: Option<String>,
    metadata: Map<String, Value>,
    mailable: Option<(String, Uuid)>,
}

/// Start a logged, tracked email to these recipients.
pub fn to(recipients: impl Recipients) -> PendingMail {
    PendingMail::default().to(recipients)
}

/// Send a mailable that sets its own recipients through the pipeline.
///
/// # Errors
///
/// When building, rendering, a query or the transport fails.
pub async fn send<M: Mailable>(mailable: M) -> laravel::Result<Delivery> {
    PendingMail::default().send(mailable).await
}

impl PendingMail {
    pub fn to(mut self, recipients: impl Recipients) -> Self {
        self.to.extend(recipients.into_addresses());
        self
    }

    pub fn cc(mut self, recipients: impl Recipients) -> Self {
        self.cc.extend(recipients.into_addresses());
        self
    }

    pub fn bcc(mut self, recipients: impl Recipients) -> Self {
        self.bcc.extend(recipients.into_addresses());
        self
    }

    /// Send through this mailer instead of `MAIL_MAILER`.
    pub fn mailer(mut self, name: impl Into<String>) -> Self {
        self.mailer = Some(name.into());
        self
    }

    /// The tenant (PHP `__tenant_id`): scopes the suppression check and is stored on the log when
    /// `tenant_enabled`.
    pub fn tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant = Some(tenant_id.into());
        self
    }

    /// A value for the log's `metadata`.
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// The model the email is about (PHP `HasMailLogs`): `mailable_type` / `mailable_id`.
    pub fn for_model(mut self, kind: impl Into<String>, id: Uuid) -> Self {
        self.mailable = Some((kind.into(), id));
        self
    }

    /// Check suppression, tag, track, send and log.
    ///
    /// # Errors
    ///
    /// When building, rendering, a query or the transport fails. A transport failure is logged
    /// with status `failed` first.
    pub async fn send<M: Mailable>(self, mailable: M) -> laravel::Result<Delivery> {
        let cfg = config();
        let mut message = mailable
            .build()?
            .to(self.to.clone())
            .cc(self.cc.clone())
            .bcc(self.bcc.clone());
        let rendered = mail::render(message.clone())?;
        let tenant = self.tenant.clone().filter(|_| cfg.tenant_enabled);

        if cfg.suppression_enabled {
            let emails: Vec<&str> = rendered.to().iter().map(Address::email).collect();
            if is_suppressed(&emails, tenant.as_deref()).await? {
                return Ok(Delivery::Suppressed);
            }
        }
        if !cfg.logging_enabled {
            self.deliver(message).await?;
            return Ok(Delivery::Sent(None));
        }

        let id = laravel::str::uuid7();
        message = message.header("X-LaravelMail-ID", id.to_string());
        if let Some(html) = rendered
            .html()
            .filter(|_| cfg.pixel_open_tracking || cfg.pixel_click_tracking)
        {
            let mut html = html.to_owned();
            if cfg.pixel_open_tracking {
                html = inject_pixel(&html, &id.to_string());
            }
            if cfg.pixel_click_tracking {
                html = rewrite_links(&html, &id.to_string());
            }
            message = message.html(html);
        }

        let email = mail::render(message.clone())?;
        match self.deliver(message).await {
            Ok(sent) => {
                let log = self.log(id, &email, MailStatus::Sent, sent, tenant).await?;
                Ok(Delivery::Sent(Some(Box::new(log))))
            }
            Err(error) => {
                self.log(id, &email, MailStatus::Failed, None, tenant)
                    .await?;
                Err(error)
            }
        }
    }

    async fn deliver(&self, message: Message) -> laravel::Result<Option<String>> {
        let sent = match &self.mailer {
            Some(name) => mail::mailer(name.clone()).send(message).await?,
            None => mail::send(message).await?,
        };
        Ok(sent.id().map(str::to_owned))
    }

    async fn log(
        &self,
        id: Uuid,
        email: &Email,
        status: MailStatus,
        provider_message_id: Option<String>,
        tenant: Option<String>,
    ) -> laravel::Result<MailLog> {
        let cfg = config();
        let header = |name: &str| {
            email
                .headers()
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        let headers: BTreeMap<String, String> = email
            .headers()
            .iter()
            .filter(|(name, _)| {
                ![
                    "to",
                    "from",
                    "cc",
                    "bcc",
                    "reply-to",
                    "subject",
                    "mime-version",
                    "content-type",
                ]
                .contains(&name.to_ascii_lowercase().as_str())
            })
            .cloned()
            .collect();
        let attachments = if cfg.store_attachments {
            attachments(email).await?
        } else {
            None
        };
        let mut tags: Vec<String> = Vec::new();
        for (_, value) in email.tags() {
            if !tags.contains(value) {
                tags.push(value.clone());
            }
        }

        create!(MailLog {
            id,
            mailer: Some(
                self.mailer
                    .clone()
                    .unwrap_or_else(|| laravel::config::config().mail.default.clone())
            ),
            subject: Some(email.subject().to_owned()),
            from: addresses(std::slice::from_ref(email.from())),
            to: addresses(email.to()),
            cc: addresses(email.cc()),
            bcc: addresses(email.bcc()),
            reply_to: addresses(email.reply_to()),
            html_body: email
                .html()
                .filter(|_| cfg.store_html_body)
                .map(str::to_owned),
            text_body: email
                .text()
                .filter(|_| cfg.store_text_body)
                .map(str::to_owned),
            headers: Some(Json(headers)),
            attachments: attachments.map(Json),
            metadata: (!self.metadata.is_empty()).then(|| Json(self.metadata.clone())),
            tags: (cfg.campaigns_enabled && !tags.is_empty()).then_some(Json(tags)),
            status,
            provider_message_id,
            mailable_type: self.mailable.as_ref().map(|(kind, _)| kind.clone()),
            mailable_id: self.mailable.as_ref().map(|(_, id)| *id),
            mail_template_id: header("X-LaravelMail-TemplateID")
                .and_then(|id| id.parse::<Uuid>().ok()),
            tenant_id: tenant,
        })
        .await
    }
}

fn addresses(list: &[impl std::borrow::Borrow<Address>]) -> Option<Json<Vec<MailAddress>>> {
    (!list.is_empty()).then(|| {
        Json(
            list.iter()
                .map(|a| MailAddress {
                    email: a.borrow().email().to_owned(),
                    name: a.borrow().name().unwrap_or_default().to_owned(),
                })
                .collect(),
        )
    })
}

/// `[{filename, content_type, size, path?, disk?}]`; files go to
/// `{attachments_path}/{Y/m/d}/{uuid}_{filename}` when `store_attachment_files`.
async fn attachments(email: &Email) -> laravel::Result<Option<Vec<LoggedAttachment>>> {
    if email.attachments().is_empty() {
        return Ok(None);
    }
    let cfg = config();
    let mut logged = Vec::new();
    for attachment in email.attachments() {
        let bytes = attachment.bytes().await?;
        let mut entry = LoggedAttachment {
            filename: Some(attachment.file_name().to_owned()),
            content_type: Some(attachment.mime_type().to_owned()),
            size: bytes.len(),
            path: None,
            disk: None,
        };
        if cfg.store_attachment_files {
            let today = Timestamp::now()
                .to_zoned_datetime(laravel::time::tz::TimeZone::UTC)
                .date();
            let path = format!(
                "{}/{}/{}_{}",
                cfg.attachments_path.trim_end_matches('/'),
                today.strftime("%Y/%m/%d"),
                laravel::str::uuid(),
                attachment.file_name()
            );
            laravel::storage::disk(&cfg.attachments_disk)?
                .put(&path, bytes)
                .await?;
            entry.path = Some(path);
            entry.disk = Some(cfg.attachments_disk.clone());
        }
        logged.push(entry);
    }
    Ok(Some(logged))
}

/// Whether any address is suppressed (for `tenant_id` when given).
///
/// # Errors
///
/// When the query fails.
pub async fn is_suppressed(emails: &[&str], tenant_id: Option<&str>) -> laravel::Result<bool> {
    if emails.is_empty() {
        return Ok(false);
    }
    let emails: Vec<String> = emails.iter().map(|e| (*e).to_owned()).collect();
    let mut query = MailSuppression::query().filter(MailSuppression::email.is_in(emails));
    if let Some(tenant) = tenant_id {
        query = query.filter(MailSuppression::tenant_id.eq(tenant));
    }
    query.exists().await
}

/// Send a logged email again from its stored fields (PHP `ResendMailAction`); the new send is
/// logged as a new row.
///
/// # Errors
///
/// When the send fails.
pub async fn resend(log: &MailLog) -> laravel::Result<Delivery> {
    let list = |field: &Option<Json<Vec<MailAddress>>>| -> Vec<Address> {
        field
            .iter()
            .flat_map(|j| j.0.iter())
            .map(|a| Address::new(&a.email).with_name(&a.name))
            .collect()
    };
    let mut message = Message::new()
        .subject(log.subject.clone().unwrap_or_default())
        .to(list(&log.to))
        .cc(list(&log.cc))
        .bcc(list(&log.bcc))
        .reply_to(list(&log.reply_to));
    if let Some(from) = list(&log.from).into_iter().next() {
        message = message.from(from);
    }
    if let Some(html) = log.html_body.clone().filter(|h| !h.is_empty()) {
        message = message.html(html);
    }
    if let Some(text) = log.text_body.clone().filter(|t| !t.is_empty()) {
        message = message.text(text);
    }
    PendingMail {
        mailer: log.mailer.clone(),
        tenant: log.tenant_id.clone(),
        ..PendingMail::default()
    }
    .send(message)
    .await
}

/// Resend a failed log (PHP `RetryFailedMailAction`): `false` when `retry_enabled` is off or
/// `metadata.retry_count` reached `retry_max_attempts`; otherwise counts the attempt, sets
/// `last_retry_at` and moves the log back to `pending`.
///
/// # Errors
///
/// When the send or the update fails.
pub async fn retry(log: &mut MailLog) -> laravel::Result<bool> {
    let cfg = config();
    if !cfg.retry_enabled {
        return Ok(false);
    }
    let mut metadata = log.metadata.clone().map(|m| m.0).unwrap_or_default();
    let count = metadata
        .get("retry_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if count >= cfg.retry_max_attempts {
        return Ok(false);
    }
    resend(log).await?;
    metadata.insert("retry_count".into(), Value::from(count + 1));
    metadata.insert(
        "last_retry_at".into(),
        Value::from(Timestamp::now().to_string()),
    );
    update!(log {
        metadata: Some(Json(metadata)),
        status: MailStatus::Pending,
    })
    .await?;
    Ok(true)
}

/// Send the active template `key` to `email` (PHP `TemplateMailChannel` / `mail:send-test`).
///
/// # Errors
///
/// When the template lookup or the send fails.
pub async fn send_template(
    key: &str,
    email: &str,
    data: Map<String, Value>,
    locale: Option<&str>,
) -> laravel::Result<Delivery> {
    let mut mail = TemplateMail::load(key, data).await?;
    if let Some(locale) = locale {
        mail = mail.locale(locale);
    }
    send(mail.to(email)).await
}
