![Laravel Rust Mail](banners/laravel-rust-mail.png)

# Laravel Rust Mail

[![Release](https://img.shields.io/github/v/release/jeffersongoncalves/laravel-rust-mail?style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-mail/releases)
[![Tests](https://img.shields.io/github/actions/workflow/status/jeffersongoncalves/laravel-rust-mail/tests.yml?branch=main&label=tests&style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-mail/actions/workflows/tests.yml)
[![License](https://img.shields.io/github/license/jeffersongoncalves/laravel-rust-mail?style=flat-square)](LICENSE.md)

Email logging, database templates and delivery tracking for [Laravel for Rust](https://laravel.com/rust). Every email sent through the package is logged (`mail_logs`), checked against a suppression list and, when enabled, gets an open pixel and tracked links. Translatable templates with automatic versions render into a mailable, with a layout, CSS inlining and `List-Unsubscribe` headers. SES (SNS), SendGrid, Postmark, Mailgun and Resend webhooks record delivery, bounce, complaint, open, click and deferral events, move the log's status, dispatch events and suppress hard bounces and complaints. On top: statistics, per-campaign reports by mail tag, signed previews, resend/retry and seven commands.

Rust port of [jeffersongoncalves/laravel-mail](https://github.com/jeffersongoncalves/laravel-mail).

> Laravel for Rust is in beta (0.x). This crate follows it and may break with it until 1.0.

## Installation

```toml
[dependencies]
jeffersongoncalves-laravel-rust-mail = "0.1"
```

```rust
use laravel_rust_mail::MailServiceProvider;

providers.add(MailServiceProvider::new()); // 5 tables, routes, commands, listeners
// .configure(|config| config.templates_default_layout = Some(layout.into()))
```

Every option of the PHP config file is a field of `MailConfig`, read from the env (below) and adjustable with `configure`.

| Env | Default | |
|---|---|---|
| `LARAVEL_MAIL_LOGGING_ENABLED` | `true` | Log sent emails |
| `LARAVEL_MAIL_STORE_HTML` / `_STORE_TEXT` / `_STORE_ATTACHMENTS` | `true` | Store bodies / attachment metadata |
| `LARAVEL_MAIL_STORE_ATTACHMENT_FILES` | `false` | Also copy attachments to `{path}/{Y/m/d}/{uuid}_{name}` |
| `LARAVEL_MAIL_ATTACHMENTS_DISK` / `_ATTACHMENTS_PATH` | `local` / `mail-attachments` | |
| `LARAVEL_MAIL_PRUNE_ENABLED` / `_PRUNE_DAYS` | `true` / `30` | `mail:prune` |
| `LARAVEL_MAIL_PRUNE_POLICIES` | | Days per status, `delivered:30,bounced:90` |
| `LARAVEL_MAIL_SUPPRESSION_ENABLED` | `false` | Block suppressed addresses, auto-suppress |
| `LARAVEL_MAIL_AUTO_SUPPRESS_HARD_BOUNCES` / `_COMPLAINTS` | `true` | |
| `LARAVEL_MAIL_TRACKING_ENABLED` | `false` | Webhook route |
| `LARAVEL_MAIL_TRACKING_ROUTE_PREFIX` | `webhooks/mail` | |
| `LARAVEL_MAIL_{SES,SENDGRID,POSTMARK,MAILGUN,RESEND}_ENABLED` | `false` | Per provider |
| `LARAVEL_MAIL_SES_VERIFY_SIGNATURE` | `false` | Verify SNS signatures |
| `LARAVEL_MAIL_SENDGRID_VERIFICATION_KEY` / `_SIGNING_SECRET` | | ECDSA public key |
| `LARAVEL_MAIL_POSTMARK_WEBHOOK_USERNAME` / `_PASSWORD` | | Basic auth |
| `LARAVEL_MAIL_MAILGUN_SIGNING_KEY` | | HMAC key |
| `LARAVEL_MAIL_RESEND_SIGNING_SECRET` | | Svix secret (`whsec_...`) |
| `LARAVEL_MAIL_PIXEL_OPEN_TRACKING` / `_CLICK_TRACKING` | `false` | Pixel and link rewriting |
| `LARAVEL_MAIL_PIXEL_ROUTE_PREFIX` | `mail/t` | |
| `LARAVEL_MAIL_PIXEL_SIGNING_KEY` | `APP_KEY` | HMAC key of tracking URLs |
| `LARAVEL_MAIL_CAMPAIGNS_ENABLED` | `false` | Record tags on the log |
| `LARAVEL_MAIL_TEMPLATES_ENABLED` | `true` | |
| `LARAVEL_MAIL_DEFAULT_LAYOUT` | | Layout with `{!! $slot !!}` |
| `LARAVEL_MAIL_INLINE_CSS` | `true` | Inline `<style>` rules |
| `LARAVEL_MAIL_UNSUBSCRIBE_ENABLED` / `_URL` / `_MAILTO` | `false` | `List-Unsubscribe`; `{email}` in the URL |
| `LARAVEL_MAIL_RETRY_ENABLED` / `_RETRY_MAX_ATTEMPTS` | `false` / `3` | |
| `LARAVEL_MAIL_PREVIEW_ENABLED` / `_PREVIEW_SIGNED_URLS` | `false` / `true` | |
| `LARAVEL_MAIL_PREVIEW_ROUTE_PREFIX` | `mail/preview` | |
| `LARAVEL_MAIL_TENANT_ENABLED` | `false` | Scope logs and suppressions by `tenant_id` |
| `APP_LOCALE`, `APP_FALLBACK_LOCALE`, `APP_AVAILABLE_LOCALES` | `en` | Template locales |

## Usage

```rust
use laravel::mail::Message;
use laravel_rust_mail::{self as mail_log, Delivery, MailTemplate, TemplateMail};
use serde_json::json;

// Send through the pipeline: suppression check, X-LaravelMail-ID, pixel/links, send, log.
let delivery = mail_log::to("taylor@example.com")
    .tenant("acme")                       // __tenant_id
    .metadata("order", 42)
    .for_model("App\\Models\\Order", order.id)
    .send(Message::new().subject("Shipped").html(html).tag("campaign", "black-friday"))
    .await?;
match delivery {
    Delivery::Sent(log) => {}            // Some(log) when logging is on
    Delivery::Suppressed => {}
}

// Templates: translatable subject/html/text, variables with examples, versions on every change.
let mail = TemplateMail::load("welcome", json!({ "name": "Taylor" }).as_object().cloned().unwrap())
    .await?
    .locale("pt_BR")
    .to("taylor@example.com");
mail_log::send(mail).await?;
mail_log::send_template("welcome", "taylor@example.com", data, Some("pt_BR")).await?; // the channel
let preview = template.preview(&data, Some("en"))?;   // subject, html, text
template.versions().await?;

// Tracking, stats and campaigns.
mail_log::record(&mut log, TrackingEventType::Opened, TrackingProvider::Pixel, details).await?;
let stats = MailStats::last_days(7);
stats.delivery_rate().await?;
CampaignReport::default().stats("black-friday").await?.to_json();

// Resend and retry.
mail_log::resend(&log).await?;
mail_log::retry(&mut log).await?;    // false when disabled or out of attempts
log.preview_url()?;                   // signed URL, None when previews are off
```

Templates use `{{ $name }}` (escaped), `{!! $name !!}` (raw) and `{{ user.name }}` for nested data. A campaign is the value of a mail tag (`Message::tag("campaign", "black-friday")`).

Events (`laravel::event`): `MailDelivered`, `MailBounced`, `MailComplained`, `MailOpened`, `MailClicked`, `MailDeferred`, each with `mail_log` and `tracking_event`. Recording the same provider event twice does nothing the second time.

### Routes and commands

| | |
|---|---|
| `POST /webhooks/mail/{ses,sendgrid,postmark,mailgun,resend}` | `503` tracking off, `404` provider off, `403` bad signature, `200 {"message":"OK"}` |
| `GET /mail/t/pixel/{id}?sig=` | 1x1 GIF; a valid signature records an open |
| `GET /mail/t/click/{id}?url=&sig=` | Records a click and redirects; `404` off, `403` bad signature, `400` unsafe URL |
| `GET /mail/preview/mail-log/{id}`, `/mail/preview/template/{id}?locale=` | Signed previews (`web` group) |
| `mail:prune [--days=]` | Delete old logs (and stored attachments), per-status policies |
| `mail:unsuppress <email>` | |
| `mail:retry [--status=failed\|bounced] [--hours=24] [--limit=100]` | Skips hard bounces |
| `mail:send-test <key> <email> [--locale=] [--data=<json>]` | |
| `mail:templates` | Key, name, active, locales, versions, last update |
| `mail:stats [--days=7]` | |
| `mail:campaign [tag] [--days=30] [--links=10]` | |

## Errors and differences

Functions return `laravel::Result`. Webhook routes answer like the PHP controller. Differences from the PHP package:

- Laravel for Rust has no `MessageSending`/`MessageSent` events, so logging, suppression and tracking happen when you send through `laravel_rust_mail::to(..)`/`send(..)`; emails sent with `laravel::mail` directly aren't logged. The mail fake records those sends as `Message` (the pipeline rebuilds the message to add headers and tracking).
- A failed transport send is logged with status `failed` before the error returns, so `mail:retry` has something to retry (PHP never sets `failed`).
- Metadata, tenant and the related model are set on the send (`metadata`, `tenant`, `for_model`) instead of coming from the mailable's view data.
- Templates replace only Blade echo tags (`{{ }}` / `{!! !!}`), not directives (`@if`, `@foreach`). spatie/laravel-translatable is replaced by a JSON `Translations` column with the same storage format.
- `TemplateMailChannel` is `send_template()`; there is no notification channel class. The locale is passed instead of `app()->setLocale()`.
- Postmark and SES signatures are checked in this crate (PHP semantics: Postmark accepts a username or a password alone, SNS has no topic pin or age limit); SendGrid, Mailgun and Resend use [laravel-rust-webhook-signatures](https://github.com/jeffersongoncalves/laravel-rust-webhook-signatures).
- Table names, model classes and the tenant column are fixed; route middleware isn't configurable (webhooks and tracking have none, previews use `web`). The `add_tags` migration is merged into the create migration. Provider `enabled` flags and every other option get env vars.
- Stats and campaign reports aggregate rows in Rust instead of SQL `GROUP BY`; daily stats are by UTC date.

## Testing

```bash
cargo test
```

On Windows, run the database tests in Docker (`rust:1`); SQLite paths on `D:\` trip the test database.

## License

The MIT License (MIT). See [LICENSE](LICENSE.md).
