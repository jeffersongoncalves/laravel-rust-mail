//! Email logging, database templates and delivery tracking for Laravel for Rust.
//!
//! Send through [`to`] / [`send`] and every email is logged (`mail_logs`), checked against the
//! suppression list and, when enabled, gets an open pixel and tracked links. Translatable
//! templates with versions render into [`TemplateMail`]. SES, SendGrid, Postmark, Mailgun and
//! Resend webhooks (and the pixel) record tracking events, move the log's status, dispatch
//! `Mail*` events and suppress hard bounces and complaints. On top: statistics, campaign reports
//! by tag, signed previews, and the `mail:prune`, `mail:unsuppress`, `mail:retry`,
//! `mail:send-test`, `mail:templates`, `mail:stats` and `mail:campaign` commands.

mod commands;
mod models;
mod preview;
mod render;
mod sending;
mod stats;
mod tracking;
mod translations;
mod webhooks;

use std::collections::BTreeMap;
use std::sync::Arc;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use commands::{
    CampaignCommand, ListTemplatesCommand, PruneCommand, RetryCommand, SendTestCommand,
    StatsCommand, UnsuppressCommand,
};
pub use models::{
    LoggedAttachment, MailAddress, MailLog, MailStatus, MailSuppression, MailTemplate,
    MailTemplateVersion, MailTrackingEvent, SuppressionReason, TemplateVariable, TrackingEventType,
    TrackingProvider,
};
pub use preview::{show_mail_log, show_template};
pub use render::{Preview, TemplateMail, escape, inline_css, render_string, unsubscribe_headers};
pub use sending::{Delivery, PendingMail, is_suppressed, resend, retry, send, send_template, to};
pub use stats::{CampaignReport, CampaignStats, DailyStats, LinkStats, MailStats};
pub use tracking::{
    EventDetails, MailBounced, MailClicked, MailComplained, MailDeferred, MailDelivered,
    MailOpened, click, click_url, inject_pixel, is_url_safe, pixel, pixel_url, record,
    rewrite_links, sign, verify_signature,
};
pub use translations::{Locales, Translations};
pub use webhooks::{canonical_message, is_valid_cert_url, validate as validate_webhook, webhook};

/// Package config: every PHP `config/laravel-mail.php` option, read from the env by
/// [`MailServiceProvider`] and adjustable in code with [`MailServiceProvider::configure`].
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools, reason = "one flag per config option")]
pub struct MailConfig {
    /// `APP_LOCALE` (default `en`): the locale templates render in.
    pub locale: String,

    /// `LARAVEL_MAIL_LOGGING_ENABLED` (true).
    pub logging_enabled: bool,
    /// `LARAVEL_MAIL_STORE_HTML` (true).
    pub store_html_body: bool,
    /// `LARAVEL_MAIL_STORE_TEXT` (true).
    pub store_text_body: bool,
    /// `LARAVEL_MAIL_STORE_ATTACHMENTS` (true): name, type and size of each attachment.
    pub store_attachments: bool,
    /// `LARAVEL_MAIL_STORE_ATTACHMENT_FILES` (false): also copy the files to a disk.
    pub store_attachment_files: bool,
    /// `LARAVEL_MAIL_ATTACHMENTS_DISK` (`local`).
    pub attachments_disk: String,
    /// `LARAVEL_MAIL_ATTACHMENTS_PATH` (`mail-attachments`).
    pub attachments_path: String,

    /// `LARAVEL_MAIL_PRUNE_ENABLED` (true).
    pub prune_enabled: bool,
    /// `LARAVEL_MAIL_PRUNE_DAYS` (30).
    pub prune_older_than_days: i64,
    /// `LARAVEL_MAIL_PRUNE_POLICIES` (`delivered:30,bounced:90`): days per status, replacing
    /// `prune_older_than_days` when set.
    pub prune_policies: BTreeMap<String, i64>,

    /// `LARAVEL_MAIL_SUPPRESSION_ENABLED` (false).
    pub suppression_enabled: bool,
    /// `LARAVEL_MAIL_AUTO_SUPPRESS_HARD_BOUNCES` (true).
    pub auto_suppress_hard_bounces: bool,
    /// `LARAVEL_MAIL_AUTO_SUPPRESS_COMPLAINTS` (true).
    pub auto_suppress_complaints: bool,

    /// `LARAVEL_MAIL_TRACKING_ENABLED` (false): the webhook route.
    pub tracking_enabled: bool,
    /// `LARAVEL_MAIL_TRACKING_ROUTE_PREFIX` (`webhooks/mail`).
    pub tracking_route_prefix: String,
    /// `LARAVEL_MAIL_SES_ENABLED` (false).
    pub ses_enabled: bool,
    /// `LARAVEL_MAIL_SES_VERIFY_SIGNATURE` (false).
    pub ses_verify_signature: bool,
    /// `LARAVEL_MAIL_SENDGRID_ENABLED` (false).
    pub sendgrid_enabled: bool,
    /// `LARAVEL_MAIL_SENDGRID_VERIFICATION_KEY`: the ECDSA public key.
    pub sendgrid_verification_key: Option<String>,
    /// `LARAVEL_MAIL_SENDGRID_SIGNING_SECRET`: used as the key when no verification key is set.
    pub sendgrid_signing_secret: Option<String>,
    /// `LARAVEL_MAIL_POSTMARK_ENABLED` (false).
    pub postmark_enabled: bool,
    /// `LARAVEL_MAIL_POSTMARK_WEBHOOK_USERNAME`.
    pub postmark_username: Option<String>,
    /// `LARAVEL_MAIL_POSTMARK_WEBHOOK_PASSWORD`.
    pub postmark_password: Option<String>,
    /// `LARAVEL_MAIL_MAILGUN_ENABLED` (false).
    pub mailgun_enabled: bool,
    /// `LARAVEL_MAIL_MAILGUN_SIGNING_KEY`.
    pub mailgun_signing_key: Option<String>,
    /// `LARAVEL_MAIL_RESEND_ENABLED` (false).
    pub resend_enabled: bool,
    /// `LARAVEL_MAIL_RESEND_SIGNING_SECRET`.
    pub resend_signing_secret: Option<String>,

    /// `LARAVEL_MAIL_PIXEL_OPEN_TRACKING` (false).
    pub pixel_open_tracking: bool,
    /// `LARAVEL_MAIL_PIXEL_CLICK_TRACKING` (false).
    pub pixel_click_tracking: bool,
    /// `LARAVEL_MAIL_PIXEL_ROUTE_PREFIX` (`mail/t`).
    pub pixel_route_prefix: String,
    /// `LARAVEL_MAIL_PIXEL_SIGNING_KEY`, else `APP_KEY`.
    pub pixel_signing_key: Option<String>,

    /// `LARAVEL_MAIL_CAMPAIGNS_ENABLED` (false): record tags on the log.
    pub campaigns_enabled: bool,

    /// `LARAVEL_MAIL_TEMPLATES_ENABLED` (true).
    pub templates_enabled: bool,
    /// `LARAVEL_MAIL_DEFAULT_LAYOUT`: a layout with `{!! $slot !!}` for templates without one.
    pub templates_default_layout: Option<String>,
    /// `LARAVEL_MAIL_INLINE_CSS` (true).
    pub templates_inline_css: bool,
    /// `LARAVEL_MAIL_UNSUBSCRIBE_ENABLED` (false).
    pub unsubscribe_enabled: bool,
    /// `LARAVEL_MAIL_UNSUBSCRIBE_URL`, with `{email}` for the (URL-encoded) recipient.
    pub unsubscribe_url: Option<String>,
    /// `LARAVEL_MAIL_UNSUBSCRIBE_MAILTO`.
    pub unsubscribe_mailto: Option<String>,

    /// `LARAVEL_MAIL_RETRY_ENABLED` (false).
    pub retry_enabled: bool,
    /// `LARAVEL_MAIL_RETRY_MAX_ATTEMPTS` (3).
    pub retry_max_attempts: i64,

    /// `LARAVEL_MAIL_PREVIEW_ENABLED` (false).
    pub preview_enabled: bool,
    /// `LARAVEL_MAIL_PREVIEW_ROUTE_PREFIX` (`mail/preview`).
    pub preview_route_prefix: String,
    /// `LARAVEL_MAIL_PREVIEW_SIGNED_URLS` (true).
    pub preview_signed_urls: bool,

    /// `LARAVEL_MAIL_TENANT_ENABLED` (false): scope logs and suppressions by `tenant_id`.
    pub tenant_enabled: bool,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            locale: "en".into(),
            logging_enabled: true,
            store_html_body: true,
            store_text_body: true,
            store_attachments: true,
            store_attachment_files: false,
            attachments_disk: "local".into(),
            attachments_path: "mail-attachments".into(),
            prune_enabled: true,
            prune_older_than_days: 30,
            prune_policies: BTreeMap::new(),
            suppression_enabled: false,
            auto_suppress_hard_bounces: true,
            auto_suppress_complaints: true,
            tracking_enabled: false,
            tracking_route_prefix: "webhooks/mail".into(),
            ses_enabled: false,
            ses_verify_signature: false,
            sendgrid_enabled: false,
            sendgrid_verification_key: None,
            sendgrid_signing_secret: None,
            postmark_enabled: false,
            postmark_username: None,
            postmark_password: None,
            mailgun_enabled: false,
            mailgun_signing_key: None,
            resend_enabled: false,
            resend_signing_secret: None,
            pixel_open_tracking: false,
            pixel_click_tracking: false,
            pixel_route_prefix: "mail/t".into(),
            pixel_signing_key: None,
            campaigns_enabled: false,
            templates_enabled: true,
            templates_default_layout: None,
            templates_inline_css: true,
            unsubscribe_enabled: false,
            unsubscribe_url: None,
            unsubscribe_mailto: None,
            retry_enabled: false,
            retry_max_attempts: 3,
            preview_enabled: false,
            preview_route_prefix: "mail/preview".into(),
            preview_signed_urls: true,
            tenant_enabled: false,
        }
    }
}

impl MailConfig {
    /// The defaults overridden by the env.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let d = Self::default();
        let flag = |key: &str, default: bool| {
            env.get::<String>(key).map_or(default, |v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "yes"
                )
            })
        };
        let text = |key: &str, default: String| {
            env.get::<String>(key)
                .filter(|v| !v.is_empty())
                .unwrap_or(default)
        };
        let opt = |key: &str| env.get::<String>(key).filter(|v| !v.is_empty());
        let num = |key: &str, default: i64| {
            env.get::<String>(key)
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };
        Self {
            locale: text("APP_LOCALE", d.locale),
            logging_enabled: flag("LARAVEL_MAIL_LOGGING_ENABLED", d.logging_enabled),
            store_html_body: flag("LARAVEL_MAIL_STORE_HTML", d.store_html_body),
            store_text_body: flag("LARAVEL_MAIL_STORE_TEXT", d.store_text_body),
            store_attachments: flag("LARAVEL_MAIL_STORE_ATTACHMENTS", d.store_attachments),
            store_attachment_files: flag(
                "LARAVEL_MAIL_STORE_ATTACHMENT_FILES",
                d.store_attachment_files,
            ),
            attachments_disk: text("LARAVEL_MAIL_ATTACHMENTS_DISK", d.attachments_disk),
            attachments_path: text("LARAVEL_MAIL_ATTACHMENTS_PATH", d.attachments_path),
            prune_enabled: flag("LARAVEL_MAIL_PRUNE_ENABLED", d.prune_enabled),
            prune_older_than_days: num("LARAVEL_MAIL_PRUNE_DAYS", d.prune_older_than_days),
            prune_policies: opt("LARAVEL_MAIL_PRUNE_POLICIES")
                .map(|v| {
                    v.split(',')
                        .filter_map(|pair| pair.split_once(':'))
                        .filter_map(|(status, days)| {
                            Some((status.trim().to_owned(), days.trim().parse().ok()?))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            suppression_enabled: flag("LARAVEL_MAIL_SUPPRESSION_ENABLED", d.suppression_enabled),
            auto_suppress_hard_bounces: flag(
                "LARAVEL_MAIL_AUTO_SUPPRESS_HARD_BOUNCES",
                d.auto_suppress_hard_bounces,
            ),
            auto_suppress_complaints: flag(
                "LARAVEL_MAIL_AUTO_SUPPRESS_COMPLAINTS",
                d.auto_suppress_complaints,
            ),
            tracking_enabled: flag("LARAVEL_MAIL_TRACKING_ENABLED", d.tracking_enabled),
            tracking_route_prefix: text(
                "LARAVEL_MAIL_TRACKING_ROUTE_PREFIX",
                d.tracking_route_prefix,
            ),
            ses_enabled: flag("LARAVEL_MAIL_SES_ENABLED", d.ses_enabled),
            ses_verify_signature: flag("LARAVEL_MAIL_SES_VERIFY_SIGNATURE", d.ses_verify_signature),
            sendgrid_enabled: flag("LARAVEL_MAIL_SENDGRID_ENABLED", d.sendgrid_enabled),
            sendgrid_verification_key: opt("LARAVEL_MAIL_SENDGRID_VERIFICATION_KEY"),
            sendgrid_signing_secret: opt("LARAVEL_MAIL_SENDGRID_SIGNING_SECRET"),
            postmark_enabled: flag("LARAVEL_MAIL_POSTMARK_ENABLED", d.postmark_enabled),
            postmark_username: opt("LARAVEL_MAIL_POSTMARK_WEBHOOK_USERNAME"),
            postmark_password: opt("LARAVEL_MAIL_POSTMARK_WEBHOOK_PASSWORD"),
            mailgun_enabled: flag("LARAVEL_MAIL_MAILGUN_ENABLED", d.mailgun_enabled),
            mailgun_signing_key: opt("LARAVEL_MAIL_MAILGUN_SIGNING_KEY"),
            resend_enabled: flag("LARAVEL_MAIL_RESEND_ENABLED", d.resend_enabled),
            resend_signing_secret: opt("LARAVEL_MAIL_RESEND_SIGNING_SECRET"),
            pixel_open_tracking: flag("LARAVEL_MAIL_PIXEL_OPEN_TRACKING", d.pixel_open_tracking),
            pixel_click_tracking: flag("LARAVEL_MAIL_PIXEL_CLICK_TRACKING", d.pixel_click_tracking),
            pixel_route_prefix: text("LARAVEL_MAIL_PIXEL_ROUTE_PREFIX", d.pixel_route_prefix),
            pixel_signing_key: opt("LARAVEL_MAIL_PIXEL_SIGNING_KEY"),
            campaigns_enabled: flag("LARAVEL_MAIL_CAMPAIGNS_ENABLED", d.campaigns_enabled),
            templates_enabled: flag("LARAVEL_MAIL_TEMPLATES_ENABLED", d.templates_enabled),
            templates_default_layout: opt("LARAVEL_MAIL_DEFAULT_LAYOUT"),
            templates_inline_css: flag("LARAVEL_MAIL_INLINE_CSS", d.templates_inline_css),
            unsubscribe_enabled: flag("LARAVEL_MAIL_UNSUBSCRIBE_ENABLED", d.unsubscribe_enabled),
            unsubscribe_url: opt("LARAVEL_MAIL_UNSUBSCRIBE_URL"),
            unsubscribe_mailto: opt("LARAVEL_MAIL_UNSUBSCRIBE_MAILTO"),
            retry_enabled: flag("LARAVEL_MAIL_RETRY_ENABLED", d.retry_enabled),
            retry_max_attempts: num("LARAVEL_MAIL_RETRY_MAX_ATTEMPTS", d.retry_max_attempts),
            preview_enabled: flag("LARAVEL_MAIL_PREVIEW_ENABLED", d.preview_enabled),
            preview_route_prefix: text("LARAVEL_MAIL_PREVIEW_ROUTE_PREFIX", d.preview_route_prefix),
            preview_signed_urls: flag("LARAVEL_MAIL_PREVIEW_SIGNED_URLS", d.preview_signed_urls),
            tenant_enabled: flag("LARAVEL_MAIL_TENANT_ENABLED", d.tenant_enabled),
        }
    }
}

/// The current config (needs the app context).
#[must_use]
pub fn config() -> MailConfig {
    laravel::config::config()
        .get::<MailConfig>()
        .cloned()
        .unwrap_or_default()
}

type Configure = Arc<dyn Fn(&mut MailConfig) + Send + Sync>;

/// Registers the config, migrations, listeners, routes and commands.
#[derive(Clone, Default)]
pub struct MailServiceProvider {
    configure: Option<Configure>,
}

impl MailServiceProvider {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Change the config after the env is read (the PHP config file's role).
    #[must_use]
    pub fn configure(
        mut self,
        configure: impl Fn(&mut MailConfig) + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(configure));
        self
    }
}

fn path(prefix: &str, rest: &str) -> String {
    format!("/{}/{rest}", prefix.trim_matches('/'))
}

impl ServiceProvider for MailServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let mut settings = MailConfig::from_env(env);
        if let Some(configure) = &self.configure {
            configure(&mut settings);
        }
        config.set(settings);
        config.set(Locales::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        let cfg = app
            .config()
            .get::<MailConfig>()
            .cloned()
            .unwrap_or_default();
        app.migrations().add(migrations());
        app.commands().add::<PruneCommand>();
        app.commands().add::<UnsuppressCommand>();
        app.commands().add::<RetryCommand>();
        app.commands().add::<SendTestCommand>();
        app.commands().add::<ListTemplatesCommand>();
        app.commands().add::<StatsCommand>();
        app.commands().add::<CampaignCommand>();
        app.events().listen(models::template_created);
        app.events().listen(models::template_updated);
        app.events().listen(tracking::suppress_bounce);
        app.events().listen(tracking::suppress_complaint);
        let (webhooks, pixel_prefix) = (
            cfg.tracking_route_prefix.clone(),
            cfg.pixel_route_prefix.clone(),
        );
        app.routing().routes(move |route| {
            route.post(&path(&webhooks, "{provider}"), webhook);
            route.get(&path(&pixel_prefix, "pixel/{id}"), pixel);
            route.get(&path(&pixel_prefix, "click/{id}"), click);
        });
        let previews = cfg.preview_route_prefix;
        app.routing().web(move |route| {
            route.get(&path(&previews, "mail-log/{id}"), show_mail_log);
            route.get(&path(&previews, "template/{id}"), show_template);
        });
    }
}

laravel::db::migrations!(fn migrations = "database/migrations");
