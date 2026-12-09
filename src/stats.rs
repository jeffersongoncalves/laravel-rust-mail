//! Totals and rates (PHP `MailStats`) and per-campaign reports by mail tag (PHP `CampaignReport`
//! and `CampaignStats`).
//!
//! ponytail: rows are aggregated in Rust, not with `GROUP BY`; fine for reports over days or
//! weeks. Move the hot paths to SQL aggregates if the period holds millions of logs.

use std::collections::{BTreeMap, HashMap, HashSet};

use laravel::db::IntoCondition;
use laravel::str::Uuid;
use laravel::time::Timestamp;
use laravel::time::tz::TimeZone;
use serde_json::{Map, Value, json};

use crate::models::{MailLog, MailStatus, MailTrackingEvent, TrackingEventType};

fn rate(count: u64, of: u64) -> f64 {
    if of == 0 {
        return 0.0;
    }
    #[expect(clippy::cast_precision_loss, reason = "counts are far below 2^52")]
    let rate = count as f64 / of as f64 * 100.0;
    (rate * 100.0).round() / 100.0
}

/// `count / of` in percent, two decimals; 0 when `of` is 0.
#[must_use]
pub fn percent(count: u64, of: u64) -> f64 {
    rate(count, of)
}

/// Totals for a period, by the logs' `created_at`.
#[derive(Clone, Copy, Debug)]
pub struct MailStats {
    pub from: Timestamp,
    pub to: Timestamp,
}

/// One row of [`MailStats::daily`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DailyStats {
    /// `YYYY-MM-DD` (UTC).
    pub date: String,
    pub sent: u64,
    pub delivered: u64,
    pub bounced: u64,
    pub complained: u64,
}

impl MailStats {
    #[must_use]
    pub const fn new(from: Timestamp, to: Timestamp) -> Self {
        Self { from, to }
    }

    /// The last `days` days.
    #[must_use]
    pub fn last_days(days: i64) -> Self {
        let to = Timestamp::now();
        Self::new(
            to - laravel::time::SignedDuration::from_hours(days * 24),
            to,
        )
    }

    fn period(&self) -> impl IntoCondition {
        MailLog::created_at.between(self.from, self.to)
    }

    async fn count(&self, condition: impl IntoCondition) -> laravel::Result<u64> {
        MailLog::query()
            .filter(self.period())
            .filter(condition)
            .count()
            .await
    }

    /// Logs that aren't `pending`.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn sent(&self) -> laravel::Result<u64> {
        self.count(MailLog::status.ne(MailStatus::Pending)).await
    }

    /// # Errors
    ///
    /// When the query fails.
    pub async fn delivered(&self) -> laravel::Result<u64> {
        self.count(MailLog::status.eq(MailStatus::Delivered)).await
    }

    /// # Errors
    ///
    /// When the query fails.
    pub async fn bounced(&self) -> laravel::Result<u64> {
        self.count(MailLog::status.eq(MailStatus::Bounced)).await
    }

    /// # Errors
    ///
    /// When the query fails.
    pub async fn complained(&self) -> laravel::Result<u64> {
        self.count(MailLog::status.eq(MailStatus::Complained)).await
    }

    async fn distinct_events(&self, kind: TrackingEventType) -> laravel::Result<u64> {
        let ids: HashSet<Uuid> = MailTrackingEvent::query()
            .filter(
                MailTrackingEvent::kind.eq(kind)
                    & MailTrackingEvent::created_at.between(self.from, self.to),
            )
            .pluck(MailTrackingEvent::mail_log_id)
            .await?
            .into_iter()
            .collect();
        Ok(ids.len() as u64)
    }

    /// Emails with at least one open in the period.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn opened(&self) -> laravel::Result<u64> {
        self.distinct_events(TrackingEventType::Opened).await
    }

    /// Emails with at least one click in the period.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn clicked(&self) -> laravel::Result<u64> {
        self.distinct_events(TrackingEventType::Clicked).await
    }

    /// Delivered / sent, in percent with two decimals.
    ///
    /// # Errors
    ///
    /// When a query fails.
    pub async fn delivery_rate(&self) -> laravel::Result<f64> {
        Ok(rate(self.delivered().await?, self.sent().await?))
    }

    /// Bounced / sent, in percent with two decimals.
    ///
    /// # Errors
    ///
    /// When a query fails.
    pub async fn bounce_rate(&self) -> laravel::Result<f64> {
        Ok(rate(self.bounced().await?, self.sent().await?))
    }

    /// Counts per UTC day, oldest first.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn daily(&self) -> laravel::Result<Vec<DailyStats>> {
        let logs = MailLog::query().filter(self.period()).get().await?;
        let mut days: BTreeMap<String, DailyStats> = BTreeMap::new();
        for log in logs {
            let date = log
                .created_at
                .to_zoned_datetime(TimeZone::UTC)
                .date()
                .to_string();
            let day = days.entry(date.clone()).or_insert_with(|| DailyStats {
                date,
                ..DailyStats::default()
            });
            day.sent += u64::from(log.status != MailStatus::Pending);
            day.delivered += u64::from(log.status == MailStatus::Delivered);
            day.bounced += u64::from(log.status == MailStatus::Bounced);
            day.complained += u64::from(log.status == MailStatus::Complained);
        }
        Ok(days.into_values().collect())
    }
}

/// Clicks on one link of a campaign.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkStats {
    pub clicks: u64,
    /// Distinct emails that clicked it.
    pub unique: u64,
}

/// Totals of one campaign (tag). Opens and clicks count distinct emails, so rates read as "% of
/// sent emails".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CampaignStats {
    pub tag: String,
    pub sent: u64,
    pub delivered: u64,
    pub bounced: u64,
    pub complained: u64,
    pub opened: u64,
    pub clicked: u64,
    /// Most clicked first.
    pub links: Vec<(String, LinkStats)>,
}

impl CampaignStats {
    #[must_use]
    pub fn rate(&self, count: u64) -> f64 {
        rate(count, self.sent)
    }

    #[must_use]
    pub fn delivery_rate(&self) -> f64 {
        self.rate(self.delivered)
    }

    #[must_use]
    pub fn bounce_rate(&self) -> f64 {
        self.rate(self.bounced)
    }

    #[must_use]
    pub fn complaint_rate(&self) -> f64 {
        self.rate(self.complained)
    }

    #[must_use]
    pub fn open_rate(&self) -> f64 {
        self.rate(self.opened)
    }

    #[must_use]
    pub fn click_rate(&self) -> f64 {
        self.rate(self.clicked)
    }

    /// Clicks among the emails that were opened.
    #[must_use]
    pub fn click_to_open_rate(&self) -> f64 {
        rate(self.clicked, self.opened)
    }

    /// PHP `toArray()`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let links: Map<String, Value> = self
            .links
            .iter()
            .map(|(url, l)| {
                (
                    url.clone(),
                    json!({ "clicks": l.clicks, "unique": l.unique }),
                )
            })
            .collect();
        json!({
            "tag": self.tag,
            "sent": self.sent,
            "delivered": self.delivered,
            "bounced": self.bounced,
            "complained": self.complained,
            "opened": self.opened,
            "clicked": self.clicked,
            "delivery_rate": self.delivery_rate(),
            "bounce_rate": self.bounce_rate(),
            "complaint_rate": self.complaint_rate(),
            "open_rate": self.open_rate(),
            "click_rate": self.click_rate(),
            "click_to_open_rate": self.click_to_open_rate(),
            "links": links,
        })
    }
}

/// Per-campaign numbers. A campaign is a mail tag (`Message::tag(name, value)`; the value is the
/// campaign), recorded on the log when `campaigns_enabled`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CampaignReport {
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

impl CampaignReport {
    #[must_use]
    pub const fn new(from: Option<Timestamp>, to: Option<Timestamp>) -> Self {
        Self { from, to }
    }

    /// Tagged logs of the period, newest first.
    async fn logs(&self) -> laravel::Result<Vec<MailLog>> {
        let mut query = MailLog::query().filter(MailLog::tags.is_not_null());
        if let Some(from) = self.from {
            query = query.filter(MailLog::created_at.ge(from));
        }
        if let Some(to) = self.to {
            query = query.filter(MailLog::created_at.le(to));
        }
        query.order_by(MailLog::created_at.desc()).get().await
    }

    /// Every tag sent in the period, most recent campaigns first.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn tags(&self) -> laravel::Result<Vec<String>> {
        let mut tags: Vec<String> = Vec::new();
        for log in self.logs().await? {
            for tag in log.tags.map(|t| t.0).unwrap_or_default() {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        Ok(tags)
    }

    /// The numbers of one tag.
    ///
    /// # Errors
    ///
    /// When a query fails.
    pub async fn stats(&self, tag: &str) -> laravel::Result<CampaignStats> {
        let logs: Vec<MailLog> = self
            .logs()
            .await?
            .into_iter()
            .filter(|log| {
                log.tags
                    .as_ref()
                    .is_some_and(|t| t.0.iter().any(|x| x == tag))
            })
            .collect();
        let count = |status: MailStatus| logs.iter().filter(|l| l.status == status).count() as u64;
        let ids: Vec<Uuid> = logs.iter().map(|l| l.id).collect();
        // ponytail: one `IN (...)` with every log id; chunk it if a campaign passes ~30k emails.
        let events = if ids.is_empty() {
            Vec::new()
        } else {
            MailTrackingEvent::query()
                .filter(
                    MailTrackingEvent::mail_log_id.is_in(ids)
                        & MailTrackingEvent::kind
                            .is_in([TrackingEventType::Opened, TrackingEventType::Clicked]),
                )
                .get()
                .await?
        };
        let distinct = |kind: TrackingEventType| {
            events
                .iter()
                .filter(|e| e.kind == kind)
                .map(|e| e.mail_log_id)
                .collect::<HashSet<_>>()
                .len() as u64
        };
        let mut links: HashMap<String, (u64, HashSet<Uuid>)> = HashMap::new();
        for event in events
            .iter()
            .filter(|e| e.kind == TrackingEventType::Clicked)
        {
            if let Some(url) = &event.url {
                let entry = links.entry(url.clone()).or_default();
                entry.0 += 1;
                entry.1.insert(event.mail_log_id);
            }
        }
        let mut links: Vec<(String, LinkStats)> = links
            .into_iter()
            .map(|(url, (clicks, unique))| {
                (
                    url,
                    LinkStats {
                        clicks,
                        unique: unique.len() as u64,
                    },
                )
            })
            .collect();
        links.sort_by(|a, b| b.1.clicks.cmp(&a.1.clicks).then_with(|| a.0.cmp(&b.0)));

        Ok(CampaignStats {
            tag: tag.to_owned(),
            sent: logs.len() as u64 - count(MailStatus::Pending),
            delivered: count(MailStatus::Delivered),
            bounced: count(MailStatus::Bounced),
            complained: count(MailStatus::Complained),
            opened: distinct(TrackingEventType::Opened),
            clicked: distinct(TrackingEventType::Clicked),
            links,
        })
    }

    /// [`stats`](Self::stats) of every [`tags`](Self::tags).
    ///
    /// # Errors
    ///
    /// When a query fails.
    pub async fn all(&self) -> laravel::Result<Vec<CampaignStats>> {
        let mut all = Vec::new();
        for tag in self.tags().await? {
            all.push(self.stats(&tag).await?);
        }
        Ok(all)
    }
}
