//! The seven artisan commands, same names, options and messages as PHP.

use laravel::console::{Console, clap};
use laravel::time::{SignedDuration, Timestamp};
use serde_json::{Map, Value};

use crate::config;
use crate::models::{
    MailLog, MailStatus, MailSuppression, MailTemplate, MailTemplateVersion, MailTrackingEvent,
    TrackingEventType,
};
use crate::sending::{retry, send_template};
use crate::stats::{CampaignReport, MailStats};

fn ago(hours: i64) -> Timestamp {
    Timestamp::now() - SignedDuration::from_hours(hours)
}

fn pct(rate: f64) -> String {
    format!("{rate}%")
}

/// `mail:prune [--days=]`.
#[derive(clap::Parser)]
#[command(
    name = "mail:prune",
    about = "Delete mail logs older than the configured number of days"
)]
pub struct PruneCommand {
    /// Number of days to keep.
    #[arg(long)]
    days: Option<i64>,
}

async fn delete_logs(logs: Vec<MailLog>) -> laravel::Result<()> {
    let cfg = config();
    for log in logs {
        if cfg.store_attachment_files {
            for attachment in log.attachments.iter().flat_map(|a| a.0.iter()) {
                if let (Some(path), Some(disk)) = (&attachment.path, &attachment.disk) {
                    laravel::storage::disk(disk)?.delete(path).await?;
                }
            }
        }
        log.delete().await?;
    }
    Ok(())
}

#[laravel::console::command]
impl PruneCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let cfg = config();
        if !cfg.prune_enabled {
            console.info("Mail log pruning is disabled.");
            return Ok(());
        }
        if !cfg.prune_policies.is_empty() && self.days.is_none() {
            let mut total = 0;
            for (status, days) in &cfg.prune_policies {
                let Some(status_value) = MailStatus::parse(status) else {
                    continue;
                };
                let logs = MailLog::query()
                    .filter(
                        MailLog::status.eq(status_value) & MailLog::created_at.lt(ago(days * 24)),
                    )
                    .get()
                    .await?;
                let count = logs.len();
                if count > 0 {
                    delete_logs(logs).await?;
                    total += count;
                    console.info(format!(
                        "Pruned {count} '{status}' mail log(s) older than {days} days."
                    ));
                }
            }
            if total == 0 {
                console.info("No mail logs to prune.");
            }
            return Ok(());
        }
        let days = self.days.unwrap_or(cfg.prune_older_than_days);
        let logs = MailLog::query()
            .filter(MailLog::created_at.lt(ago(days * 24)))
            .get()
            .await?;
        if logs.is_empty() {
            console.info("No mail logs to prune.");
            return Ok(());
        }
        let count = logs.len();
        delete_logs(logs).await?;
        console.info(format!(
            "Pruned {count} mail log(s) older than {days} days."
        ));
        Ok(())
    }
}

/// `mail:unsuppress <email>`.
#[derive(clap::Parser)]
#[command(
    name = "mail:unsuppress",
    about = "Remove an email address from the suppression list"
)]
pub struct UnsuppressCommand {
    /// The email address to unsuppress.
    email: String,
}

#[laravel::console::command]
impl UnsuppressCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let count = MailSuppression::query()
            .filter(MailSuppression::email.eq(&self.email))
            .delete()
            .await?;
        if count == 0 {
            console.warn(format!(
                "Email {} was not found in the suppression list.",
                self.email
            ));
        } else {
            console.info(format!("Removed {} from the suppression list.", self.email));
        }
        Ok(())
    }
}

/// `mail:retry [--status=failed] [--hours=24] [--limit=100]`.
#[derive(clap::Parser)]
#[command(
    name = "mail:retry",
    about = "Retry sending failed or soft-bounced emails"
)]
pub struct RetryCommand {
    /// Status to retry (failed or bounced).
    #[arg(long, default_value = "failed")]
    status: String,
    /// Only retry emails from the last N hours.
    #[arg(long, default_value_t = 24)]
    hours: i64,
    /// Maximum number of emails to retry.
    #[arg(long, default_value_t = 100)]
    limit: u64,
}

#[laravel::console::command]
impl RetryCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        if !config().retry_enabled {
            console.info("Mail retry is disabled.");
            return Ok(());
        }
        let status = if self.status == "bounced" {
            MailStatus::Bounced
        } else {
            MailStatus::Failed
        };
        let logs = MailLog::query()
            .filter(MailLog::status.eq(status) & MailLog::created_at.ge(ago(self.hours)))
            .limit(self.limit)
            .get()
            .await?;
        if logs.is_empty() {
            console.info("No emails to retry.");
            return Ok(());
        }
        let (mut retried, mut skipped) = (0, 0);
        for mut log in logs {
            if status == MailStatus::Bounced {
                let latest = MailTrackingEvent::query()
                    .filter(
                        MailTrackingEvent::mail_log_id.eq(log.id)
                            & MailTrackingEvent::kind.eq(TrackingEventType::Bounced),
                    )
                    .order_by(MailTrackingEvent::created_at.desc())
                    .first()
                    .await?;
                if latest.is_some_and(|event| event.is_hard_bounce()) {
                    skipped += 1;
                    continue;
                }
            }
            if retry(&mut log).await? {
                retried += 1;
            } else {
                skipped += 1;
            }
        }
        console.info(format!("Retried {retried} email(s), skipped {skipped}."));
        Ok(())
    }
}

/// `mail:send-test <key> <email> [--locale=] [--data=<json>]`.
#[derive(clap::Parser)]
#[command(
    name = "mail:send-test",
    about = "Send a test email using a mail template"
)]
pub struct SendTestCommand {
    /// The template key.
    key: String,
    /// Recipient email address.
    email: String,
    /// Locale for the template.
    #[arg(long)]
    locale: Option<String>,
    /// JSON-encoded data for template variables.
    #[arg(long)]
    data: Option<String>,
}

#[laravel::console::command]
impl SendTestCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let mut data: Map<String, Value> =
            serde_json::from_str(self.data.as_deref().unwrap_or("{}")).unwrap_or_default();
        let Some(template) = MailTemplate::find_active(&self.key).await? else {
            let message = format!("Template with key '{}' not found or inactive.", self.key);
            console.error(&message);
            return Err(laravel::Error::msg(message));
        };
        for (name, example) in template.example_data() {
            data.entry(name).or_insert(example);
        }
        send_template(&self.key, &self.email, data, self.locale.as_deref()).await?;
        console.info(format!(
            "Test email sent to {} using template '{}'.",
            self.email, self.key
        ));
        Ok(())
    }
}

/// `mail:templates`.
#[derive(clap::Parser)]
#[command(name = "mail:templates", about = "List all mail templates")]
pub struct ListTemplatesCommand;

#[laravel::console::command]
impl ListTemplatesCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let templates = MailTemplate::query()
            .order_by(MailTemplate::key.asc())
            .get()
            .await?;
        if templates.is_empty() {
            console.info("No templates found.");
            return Ok(());
        }
        let mut rows = Vec::new();
        for t in templates {
            let versions = MailTemplateVersion::query()
                .filter(MailTemplateVersion::mail_template_id.eq(t.id))
                .count()
                .await?;
            rows.push([
                t.key.clone(),
                t.name.clone(),
                if t.is_active { "Yes" } else { "No" }.to_owned(),
                t.subject.locales().collect::<Vec<_>>().join(", "),
                versions.to_string(),
                t.updated_at.strftime("%Y-%m-%d %H:%M").to_string(),
            ]);
        }
        console.table(
            [
                "Key",
                "Name",
                "Active",
                "Locales",
                "Versions",
                "Last Updated",
            ],
            rows,
        );
        Ok(())
    }
}

/// `mail:stats [--days=7]`.
#[derive(clap::Parser)]
#[command(name = "mail:stats", about = "Show email statistics")]
pub struct StatsCommand {
    /// Number of days to show stats for.
    #[arg(long, default_value_t = 7)]
    days: i64,
}

#[laravel::console::command]
impl StatsCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let stats = MailStats::last_days(self.days);
        let sent = stats.sent().await?;
        let (delivered, bounced) = (stats.delivered().await?, stats.bounced().await?);
        let (complained, opened, clicked) = (
            stats.complained().await?,
            stats.opened().await?,
            stats.clicked().await?,
        );
        let of_sent = |count: u64| {
            if sent > 0 {
                pct(crate::stats::percent(count, sent))
            } else {
                "0%".to_owned()
            }
        };
        console.info(format!("Mail statistics for the last {} days:", self.days));
        console.table(
            ["Metric", "Count", "Rate"],
            [
                ["Sent".to_owned(), sent.to_string(), "-".to_owned()],
                [
                    "Delivered".to_owned(),
                    delivered.to_string(),
                    pct(stats.delivery_rate().await?),
                ],
                [
                    "Bounced".to_owned(),
                    bounced.to_string(),
                    pct(stats.bounce_rate().await?),
                ],
                [
                    "Complained".to_owned(),
                    complained.to_string(),
                    of_sent(complained),
                ],
                ["Opened".to_owned(), opened.to_string(), of_sent(opened)],
                ["Clicked".to_owned(), clicked.to_string(), of_sent(clicked)],
            ],
        );
        Ok(())
    }
}

/// `mail:campaign [tag] [--days=30] [--links=10]`.
#[derive(clap::Parser)]
#[command(
    name = "mail:campaign",
    about = "Show delivery, open and click rates per campaign (mail tag)"
)]
pub struct CampaignCommand {
    /// Show one campaign in detail, with its most clicked links.
    tag: Option<String>,
    /// Only emails sent in the last N days (0 = all time).
    #[arg(long, default_value_t = 30)]
    days: i64,
    /// How many links to list.
    #[arg(long, default_value_t = 10)]
    links: usize,
}

#[laravel::console::command]
impl CampaignCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        if !config().campaigns_enabled {
            console.warn("Campaign tracking is off: set LARAVEL_MAIL_CAMPAIGNS_ENABLED=true.");
        }
        let from = (self.days > 0).then(|| ago(self.days * 24));
        let report = CampaignReport::new(from, None);
        let Some(tag) = self.tag else {
            let campaigns = report.all().await?;
            if campaigns.is_empty() {
                console.info("No tagged emails in this period.");
                return Ok(());
            }
            console.table(
                [
                    "Campaign",
                    "Sent",
                    "Delivered",
                    "Opened",
                    "Clicked",
                    "Bounced",
                    "Complained",
                ],
                campaigns.iter().map(|s| {
                    [
                        s.tag.clone(),
                        s.sent.to_string(),
                        pct(s.delivery_rate()),
                        pct(s.open_rate()),
                        pct(s.click_rate()),
                        pct(s.bounce_rate()),
                        pct(s.complaint_rate()),
                    ]
                }),
            );
            return Ok(());
        };
        let s = report.stats(&tag).await?;
        console.info(format!("Campaign \"{tag}\""));
        let row = |name: &str, count: String, rate: String| [name.to_owned(), count, rate];
        console.table(
            ["Metric", "Count", "Rate"],
            [
                row("Sent", s.sent.to_string(), "-".into()),
                row("Delivered", s.delivered.to_string(), pct(s.delivery_rate())),
                row("Opened", s.opened.to_string(), pct(s.open_rate())),
                row("Clicked", s.clicked.to_string(), pct(s.click_rate())),
                row("Click-to-open", "-".into(), pct(s.click_to_open_rate())),
                row("Bounced", s.bounced.to_string(), pct(s.bounce_rate())),
                row(
                    "Complained",
                    s.complained.to_string(),
                    pct(s.complaint_rate()),
                ),
            ],
        );
        if !s.links.is_empty() {
            console.table(
                ["Link", "Clicks", "Unique"],
                s.links
                    .iter()
                    .take(self.links.max(1))
                    .map(|(url, l)| [url.clone(), l.clicks.to_string(), l.unique.to_string()]),
            );
        }
        Ok(())
    }
}
