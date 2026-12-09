use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use laravel::axum::http::HeaderMap;
use laravel::config::Env;
use laravel::db::Json;
use laravel::http::client;
use laravel::mail::{self, Attachment, Message};
use laravel::model::{create, update};
use laravel::testing::prelude::*;
use laravel::time::{SignedDuration, Timestamp};
use laravel_rust_mail::{
    CampaignReport, Delivery, LoggedAttachment, MailAddress, MailBounced, MailClicked,
    MailComplained, MailConfig, MailDeferred, MailDelivered, MailLog, MailOpened,
    MailServiceProvider, MailStats, MailStatus, MailSuppression, MailTemplate, MailTemplateVersion,
    MailTrackingEvent, SuppressionReason, TemplateMail, TemplateVariable, TrackingEventType,
    TrackingProvider, Translations, canonical_message, click_url, inject_pixel, is_url_safe,
    is_valid_cert_url, pixel_url, record, render_string, resend, retry, rewrite_links,
    send_template, sign, to, validate_webhook, verify_signature,
};
use ring::rand::SystemRandom;
use ring::{hmac, signature};
use serde_json::{Map, Value, json};

fn app(name: &str, extra: &[(&str, &str)]) -> Application {
    let mut env = vec![
        ("APP_ENV".to_owned(), "testing".to_owned()),
        (
            "APP_KEY".to_owned(),
            "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned(),
        ),
        ("APP_URL".to_owned(), "https://example.com".to_owned()),
        ("APP_AVAILABLE_LOCALES".to_owned(), "en,pt_BR".to_owned()),
        ("SESSION_DRIVER".to_owned(), "memory".to_owned()),
        ("DB_CONNECTION".to_owned(), "primary".to_owned()),
        (
            "DATABASE_URL".to_owned(),
            format!("sqlite://target/mail-{name}.sqlite?mode=rwc"),
        ),
    ];
    env.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    Application::configure()
        .replace_env(Env::from_iter(env))
        .with_providers(|providers| {
            providers.add(MailServiceProvider::new());
        })
        .refresh_database()
        .create()
}

fn data(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn address(email: &str) -> Option<Json<Vec<MailAddress>>> {
    Some(Json(vec![MailAddress {
        email: email.to_owned(),
        name: String::new(),
    }]))
}

async fn mail_log(provider_message_id: &str) -> laravel::Result<MailLog> {
    create!(MailLog {
        mailer: Some("smtp".to_owned()),
        subject: Some("Hello".to_owned()),
        to: address("user@example.com"),
        html_body: Some("<p>Hello</p>".to_owned()),
        status: MailStatus::Sent,
        provider_message_id: Some(provider_message_id.to_owned()),
    })
    .await
}

async fn template(key: &str) -> laravel::Result<MailTemplate> {
    create!(MailTemplate {
        key: key.to_owned(),
        name: "Welcome".to_owned(),
        subject: Translations::from([
            ("en", "Welcome {{ $name }}"),
            ("pt_BR", "Bem-vindo {{ $name }}")
        ]),
        html_body: Translations::from([
            ("en", "<p>Hello {{ $name }}</p>"),
            ("pt_BR", "<p>Olá {{ $name }}</p>")
        ]),
        text_body: Some(Translations::from([("en", "Hello {{ $name }}")])),
        variables: Some(Json(vec![TemplateVariable {
            name: "name".to_owned(),
            kind: "string".to_owned(),
            example: json!("World"),
        }])),
        is_active: true,
    })
    .await
}

async fn events(log: &MailLog) -> laravel::Result<Vec<MailTrackingEvent>> {
    log.tracking_events().await
}

async fn fresh(log: &MailLog) -> laravel::Result<MailLog> {
    Ok(MailLog::find(log.id).await?.expect("the log exists"))
}

fn ago(days: i64) -> Timestamp {
    Timestamp::now() - SignedDuration::from_hours(days * 24)
}

// ---- Logging ----

#[tokio::test]
async fn logs_a_sent_email_with_addresses_bodies_and_headers() {
    app("logging", &[])
        .scope(async || {
            let fake = mail::fake();
            let message = Message::new()
                .subject("Order shipped")
                .from(("shop@example.com", "Shop"))
                .cc("cc@example.com")
                .bcc("bcc@example.com")
                .html("<p>Shipped</p>")
                .text("Shipped")
                .header("X-Custom", "yes");
            let log = to(("ann@example.com", "Ann"))
                .send(message)
                .await?
                .log()
                .expect("logged");

            fake.assert_sent_times::<Message>(1);
            let sent = &fake.sent::<Message>()[0];
            assert!(
                sent.headers()
                    .iter()
                    .any(|(n, v)| n == "X-LaravelMail-ID" && *v == log.id.to_string())
            );

            let log = fresh(&log).await?;
            assert_eq!(log.status, MailStatus::Sent);
            assert_eq!(log.subject.as_deref(), Some("Order shipped"));
            assert_eq!(log.to.as_ref().unwrap().0[0].email, "ann@example.com");
            assert_eq!(log.to.as_ref().unwrap().0[0].name, "Ann");
            assert_eq!(log.from.as_ref().unwrap().0[0].name, "Shop");
            assert_eq!(log.cc.as_ref().unwrap().0[0].email, "cc@example.com");
            assert_eq!(log.bcc.as_ref().unwrap().0[0].email, "bcc@example.com");
            assert_eq!(log.html_body.as_deref(), Some("<p>Shipped</p>"));
            assert_eq!(log.text_body.as_deref(), Some("Shipped"));
            let headers = &log.headers.as_ref().unwrap().0;
            assert_eq!(headers.get("X-Custom").map(String::as_str), Some("yes"));
            assert!(headers.contains_key("X-LaravelMail-ID"));
            assert!(!headers.keys().any(|k| k.eq_ignore_ascii_case("subject")));
            assert_eq!(log.reply_to, None);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn does_not_store_bodies_when_disabled() {
    app(
        "no-bodies",
        &[
            ("LARAVEL_MAIL_STORE_HTML", "false"),
            ("LARAVEL_MAIL_STORE_TEXT", "false"),
        ],
    )
    .scope(async || {
        let _fake = mail::fake();
        let log = to("a@example.com")
            .send(Message::new().html("<p>x</p>").text("x"))
            .await?
            .log()
            .unwrap();
        let log = fresh(&log).await?;
        assert_eq!(log.html_body, None);
        assert_eq!(log.text_body, None);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn does_not_log_when_logging_is_disabled() {
    app("no-logging", &[("LARAVEL_MAIL_LOGGING_ENABLED", "false")])
        .scope(async || {
            let fake = mail::fake();
            let delivery = to("a@example.com").send(Message::new().text("x")).await?;
            assert!(matches!(delivery, Delivery::Sent(None)));
            fake.assert_sent_times::<Message>(1);
            assert!(
                fake.sent::<Message>()[0]
                    .headers()
                    .iter()
                    .all(|(n, _)| n != "X-LaravelMail-ID")
            );
            assert_eq!(MailLog::query().count().await?, 0);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn records_metadata_tenant_and_model() {
    app("metadata", &[("LARAVEL_MAIL_TENANT_ENABLED", "true")])
        .scope(async || {
            let _fake = mail::fake();
            let order = laravel::str::uuid7();
            let log = to("a@example.com")
                .tenant("acme")
                .metadata("order", 42)
                .for_model("App\\Models\\Order", order)
                .send(Message::new().text("x"))
                .await?
                .log()
                .unwrap();
            let log = fresh(&log).await?;
            assert_eq!(log.tenant_id.as_deref(), Some("acme"));
            assert_eq!(log.meta("order"), Some(&json!(42)));
            assert_eq!(
                MailLog::for_mailable("App\\Models\\Order", order)
                    .await?
                    .len(),
                1
            );
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn stores_attachment_metadata_and_files_when_enabled() {
    app(
        "attachments",
        &[("LARAVEL_MAIL_STORE_ATTACHMENT_FILES", "true")],
    )
    .scope(async || {
        let _fake = mail::fake();
        laravel::storage::fake("local")?;
        let message = Message::new()
            .text("x")
            .attach(Attachment::from_bytes(b"hello".to_vec(), "a.txt"));
        let log = to("a@example.com").send(message).await?.log().unwrap();
        let attachment: LoggedAttachment = fresh(&log).await?.attachments.unwrap().0[0].clone();
        assert_eq!(attachment.filename.as_deref(), Some("a.txt"));
        assert_eq!(attachment.size, 5);
        assert_eq!(attachment.disk.as_deref(), Some("local"));
        let path = attachment.path.unwrap();
        assert!(path.starts_with("mail-attachments/") && path.ends_with("_a.txt"));
        assert!(laravel::storage::disk("local")?.exists(&path).await?);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn keeps_only_attachment_metadata_by_default() {
    app("attachments-meta", &[])
        .scope(async || {
            let _fake = mail::fake();
            let message = Message::new()
                .text("x")
                .attach(Attachment::from_bytes(b"hello".to_vec(), "a.txt"));
            let log = to("a@example.com").send(message).await?.log().unwrap();
            let attachment = fresh(&log).await?.attachments.unwrap().0[0].clone();
            assert_eq!((attachment.path, attachment.disk), (None, None));
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn records_campaign_tags_only_when_enabled() {
    app("tags-on", &[("LARAVEL_MAIL_CAMPAIGNS_ENABLED", "true")])
        .scope(async || {
            let _fake = mail::fake();
            let message = Message::new()
                .text("x")
                .tag("campaign", "black-friday")
                .tag("segment", "vip");
            let log = to("a@example.com").send(message).await?.log().unwrap();
            assert_eq!(
                fresh(&log).await?.tags.unwrap().0,
                vec!["black-friday", "vip"]
            );
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
    app("tags-off", &[])
        .scope(async || {
            let _fake = mail::fake();
            let log = to("a@example.com")
                .send(Message::new().text("x").tag("campaign", "bf"))
                .await?
                .log()
                .unwrap();
            assert_eq!(fresh(&log).await?.tags, None);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

// ---- Suppression ----

#[tokio::test]
async fn blocks_sending_to_a_suppressed_address() {
    app(
        "suppressed",
        &[("LARAVEL_MAIL_SUPPRESSION_ENABLED", "true")],
    )
    .scope(async || {
        let fake = mail::fake();
        MailSuppression::suppress("blocked@example.com", None).await?;
        let delivery = to("blocked@example.com")
            .send(Message::new().text("x"))
            .await?;
        assert!(matches!(delivery, Delivery::Suppressed));
        fake.assert_nothing_sent();

        assert!(
            to("ok@example.com")
                .send(Message::new().text("x"))
                .await?
                .is_sent()
        );
        fake.assert_sent_times::<Message>(1);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ignores_the_list_when_suppression_is_disabled() {
    app("suppression-off", &[])
        .scope(async || {
            let _fake = mail::fake();
            MailSuppression::suppress("blocked@example.com", None).await?;
            assert!(
                to("blocked@example.com")
                    .send(Message::new().text("x"))
                    .await?
                    .is_sent()
            );
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn auto_suppresses_hard_bounces_and_complaints_once() {
    app(
        "auto-suppress",
        &[("LARAVEL_MAIL_SUPPRESSION_ENABLED", "true")],
    )
    .scope(async || {
        let mut log = mail_log("m-1").await?;
        let bounce = |kind: &str, id: &str| laravel_rust_mail::EventDetails {
            recipient: Some("user@example.com".into()),
            bounce_type: Some(kind.into()),
            provider_event_id: Some(id.into()),
            ..Default::default()
        };
        record(
            &mut log,
            TrackingEventType::Bounced,
            TrackingProvider::Ses,
            bounce("Transient/General", "e1"),
        )
        .await?;
        assert_eq!(MailSuppression::query().count().await?, 0);

        record(
            &mut log,
            TrackingEventType::Bounced,
            TrackingProvider::Ses,
            bounce("Permanent/General", "e2"),
        )
        .await?;
        let row = MailSuppression::first_where(MailSuppression::email.eq("user@example.com"))
            .await?
            .unwrap();
        assert_eq!(row.reason, SuppressionReason::HardBounce);
        assert_eq!(row.provider.as_deref(), Some("ses"));
        assert_eq!(row.mail_log_id, Some(log.id));

        let complaint = laravel_rust_mail::EventDetails {
            recipient: Some("user@example.com".into()),
            provider_event_id: Some("e3".into()),
            ..Default::default()
        };
        record(
            &mut log,
            TrackingEventType::Complained,
            TrackingProvider::Ses,
            complaint,
        )
        .await?;
        assert_eq!(MailSuppression::query().count().await?, 1);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn auto_suppresses_complaints() {
    app(
        "complaints",
        &[("LARAVEL_MAIL_SUPPRESSION_ENABLED", "true")],
    )
    .scope(async || {
        let mut log = mail_log("m-1").await?;
        let details = laravel_rust_mail::EventDetails {
            recipient: Some("angry@example.com".into()),
            ..Default::default()
        };
        record(
            &mut log,
            TrackingEventType::Complained,
            TrackingProvider::Postmark,
            details,
        )
        .await?;
        let row = MailSuppression::first_where(MailSuppression::email.eq("angry@example.com"))
            .await?
            .unwrap();
        assert_eq!(row.reason, SuppressionReason::Complaint);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unsuppress_command_removes_or_warns() {
    let app = app("unsuppress", &[]);
    app.scope(async || {
        MailSuppression::suppress("x@example.com", None).await?;
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app.command("mail:unsuppress x@example.com")
        .await
        .assert_successful()
        .assert_error_output_contains("Removed x@example.com from the suppression list.");
    app.command("mail:unsuppress x@example.com")
        .await
        .assert_successful()
        .assert_error_output_contains("Email x@example.com was not found in the suppression list.");
}

// ---- Tracking events ----

#[tokio::test]
async fn records_an_event_once_moves_the_status_and_dispatches() {
    app("recorder", &[])
        .scope(async || {
            let events = laravel::event::fake();
            let mut log = mail_log("m-1").await?;
            let details = laravel_rust_mail::EventDetails {
                provider_event_id: Some("evt-1".into()),
                ..Default::default()
            };
            let (_, created) = record(
                &mut log,
                TrackingEventType::Delivered,
                TrackingProvider::Mailgun,
                details.clone(),
            )
            .await?;
            assert!(created);
            let (_, again) = record(
                &mut log,
                TrackingEventType::Delivered,
                TrackingProvider::Mailgun,
                details,
            )
            .await?;
            assert!(!again);
            assert_eq!(fresh(&log).await?.status, MailStatus::Delivered);
            assert_eq!(MailTrackingEvent::query().count().await?, 1);
            events.assert_dispatched_times::<MailDelivered>(1);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn dispatches_one_event_per_type() {
    app("event-types", &[])
        .scope(async || {
            let events = laravel::event::fake();
            let mut log = mail_log("m-1").await?;
            for kind in [
                TrackingEventType::Bounced,
                TrackingEventType::Complained,
                TrackingEventType::Opened,
                TrackingEventType::Clicked,
                TrackingEventType::Deferred,
            ] {
                let details = laravel_rust_mail::EventDetails {
                    provider_event_id: Some(format!("e-{kind}")),
                    ..Default::default()
                };
                record(&mut log, kind, TrackingProvider::Resend, details).await?;
            }
            events.assert_dispatched_times::<MailBounced>(1);
            events.assert_dispatched_times::<MailComplained>(1);
            events.assert_dispatched_times::<MailOpened>(1);
            events.assert_dispatched_times::<MailClicked>(1);
            events.assert_dispatched_times::<MailDeferred>(1);
            assert_eq!(events_count(&log).await?, 5);
            // Opens, clicks and deferrals don't move the status.
            assert_eq!(fresh(&log).await?.status, MailStatus::Complained);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

async fn events_count(log: &MailLog) -> laravel::Result<usize> {
    Ok(events(log).await?.len())
}

// ---- Pixel tracker ----

#[tokio::test]
async fn pixel_tracker_rewrites_html() {
    app("pixel-unit", &[])
        .scope(async || {
            let html = inject_pixel("<html><BODY><p>Hi</p></BODY></html>", "abc");
            assert!(html.contains(r#"<img src="https://example.com/mail/t/pixel/abc?sig="#));
            assert!(html.find("<img").unwrap() < html.find("</BODY>").unwrap());
            assert!(inject_pixel("<p>Hi</p>", "abc").ends_with(r#"border:0;" />"#));

            let links = rewrite_links(
                r##"<a href="https://acme.test/a?x=1&y=2">A</a> <a class="b" href='http://acme.test/b'>B</a>
                <a href="mailto:a@b.c">m</a><a href="tel:123">t</a><a href="#top">h</a>
                <a href="javascript:alert(1)">j</a><a href="https://example.com/mail/t/click/abc?url=x">done</a>"##,
                "abc",
            );
            assert_eq!(links.matches("/mail/t/click/abc?url=").count(), 3);
            assert!(links.contains(r#"<a class="b" href='https://example.com/mail/t/click/abc?url="#));
            for kept in [r#"href="mailto:a@b.c""#, r#"href="tel:123""#, "href=\"#top\"", r#"href="javascript:alert(1)""#] {
                assert!(links.contains(kept), "{kept}");
            }
            assert!(links.contains("&amp;sig="));
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn pixel_tracker_signs_urls() {
    app("pixel-sign", &[])
        .scope(async || {
            let url = pixel_url("abc");
            assert_eq!(
                url,
                format!("https://example.com/mail/t/pixel/abc?sig={}", sign("abc"))
            );
            assert!(verify_signature("abc", &sign("abc")));
            assert!(!verify_signature("abc", "deadbeef"));
            assert!(!verify_signature("abc", "not-hex"));

            let click = click_url("abc", "https://acme.test/?a=1");
            let encoded: String = url::form_urlencoded::byte_serialize(
                BASE64.encode("https://acme.test/?a=1").as_bytes(),
            )
            .collect();
            assert!(click.contains(&format!("url={encoded}")));
            assert!(click.ends_with(&format!("sig={}", sign("abchttps://acme.test/?a=1"))));

            assert!(is_url_safe("https://acme.test") && is_url_safe("HTTP://acme.test"));
            for unsafe_url in [
                "//evil.test",
                "javascript:alert(1)",
                "ftp://x",
                "data:text/html,x",
                "/relative",
            ] {
                assert!(!is_url_safe(unsafe_url), "{unsafe_url}");
            }
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn signing_key_overrides_the_app_key() {
    let with_app_key = app("pixel-appkey", &[])
        .scope(async || Ok::<_, laravel::Error>(sign("abc")))
        .await
        .unwrap();
    let with_key = app("pixel-key", &[("LARAVEL_MAIL_PIXEL_SIGNING_KEY", "secret")])
        .scope(async || Ok::<_, laravel::Error>(sign("abc")))
        .await
        .unwrap();
    let expected =
        hex::encode(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, b"secret"), b"abc").as_ref());
    assert_eq!(with_key, expected);
    assert_ne!(with_app_key, with_key);
}

#[tokio::test]
async fn injects_the_pixel_and_rewrites_links_when_sending() {
    app(
        "pixel-send",
        &[
            ("LARAVEL_MAIL_PIXEL_OPEN_TRACKING", "true"),
            ("LARAVEL_MAIL_PIXEL_CLICK_TRACKING", "true"),
        ],
    )
    .scope(async || {
        let fake = mail::fake();
        let message =
            Message::new().html(r#"<html><body><a href="https://acme.test">Go</a></body></html>"#);
        let log = to("a@example.com").send(message).await?.log().unwrap();
        let html = fake.sent::<Message>()[0].html().unwrap().to_owned();
        assert!(html.contains(&format!("/mail/t/pixel/{}?sig=", log.id)));
        assert!(html.contains(&format!("/mail/t/click/{}?url=", log.id)));
        assert_eq!(fresh(&log).await?.html_body.as_deref(), Some(html.as_str()));

        // No HTML body: nothing to do.
        to("a@example.com")
            .send(Message::new().text("plain"))
            .await?;
        assert_eq!(fake.sent::<Message>()[1].html(), None);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn leaves_html_alone_when_tracking_is_off() {
    app("pixel-off", &[])
        .scope(async || {
            let fake = mail::fake();
            let html = r#"<a href="https://acme.test">Go</a>"#;
            to("a@example.com").send(Message::new().html(html)).await?;
            assert_eq!(fake.sent::<Message>()[0].html(), Some(html));
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn pixel_route_serves_a_gif_and_records_opens() {
    let app = app(
        "pixel-route",
        &[("LARAVEL_MAIL_PIXEL_OPEN_TRACKING", "true")],
    );
    let (log, url) = app
        .scope(async || {
            let log = mail_log("m-1").await?;
            let url = pixel_url(&log.id.to_string());
            Ok::<_, laravel::Error>((log, url))
        })
        .await
        .unwrap();
    let response = app.get(&url).header("user-agent", "Mail/1.0").await;
    response
        .assert_status(200)
        .assert_header("content-type", "image/gif");
    app.get(format!(
        "https://example.com/mail/t/pixel/{}?sig=bad",
        log.id
    ))
    .await
    .assert_status(200);
    app.get(format!(
        "https://example.com/mail/t/pixel/{}?sig=x",
        laravel::str::uuid7()
    ))
    .await
    .assert_status(200);
    app.scope(async || {
        let events = events(&log).await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, TrackingEventType::Opened);
        assert_eq!(events[0].provider, TrackingProvider::Pixel);
        assert_eq!(
            events[0].payload.as_ref().unwrap().0["user_agent"],
            json!("Mail/1.0")
        );
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn click_route_records_and_redirects() {
    let app = app(
        "click-route",
        &[("LARAVEL_MAIL_PIXEL_CLICK_TRACKING", "true")],
    );
    let (log, good, id) = app
        .scope(async || {
            let log = mail_log("m-1").await?;
            let id = log.id.to_string();
            Ok::<_, laravel::Error>((log, click_url(&id, "https://acme.test/page"), id))
        })
        .await
        .unwrap();
    app.get(&good)
        .await
        .assert_redirect_to("https://acme.test/page");

    let (bad_sig, unsafe_url, bad_base64) = app
        .scope(async || {
            let unsafe_target = "javascript:alert(1)";
            Ok::<_, laravel::Error>((
                format!(
                    "/mail/t/click/{id}?url={}&sig=bad",
                    BASE64.encode("https://acme.test/page")
                ),
                format!(
                    "/mail/t/click/{id}?url={}&sig={}",
                    BASE64.encode(unsafe_target),
                    sign(&format!("{id}{unsafe_target}"))
                ),
                format!("/mail/t/click/{id}?url=%25%25%25&sig=x"),
            ))
        })
        .await
        .unwrap();
    app.get(bad_sig).await.assert_status(403);
    app.get(unsafe_url).await.assert_status(400);
    app.get(bad_base64).await.assert_status(400);
    app.get(format!("/mail/t/click/{id}"))
        .await
        .assert_status(403);
    app.scope(async || {
        let events = events(&log).await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, TrackingEventType::Clicked);
        assert_eq!(events[0].url.as_deref(), Some("https://acme.test/page"));
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn click_route_is_404_when_click_tracking_is_off() {
    let app = app("click-off", &[]);
    app.get(format!(
        "/mail/t/click/{}?url=x&sig=y",
        laravel::str::uuid7()
    ))
    .await
    .assert_status(404);
}

// ---- Webhooks ----

async fn tracking_app(name: &str, extra: &[(&str, &str)]) -> Application {
    let mut env = vec![
        ("LARAVEL_MAIL_TRACKING_ENABLED", "true"),
        ("LARAVEL_MAIL_SES_ENABLED", "true"),
        ("LARAVEL_MAIL_SENDGRID_ENABLED", "true"),
        ("LARAVEL_MAIL_POSTMARK_ENABLED", "true"),
        ("LARAVEL_MAIL_MAILGUN_ENABLED", "true"),
        ("LARAVEL_MAIL_RESEND_ENABLED", "true"),
    ];
    env.extend_from_slice(extra);
    app(name, &env)
}

async fn with_log(app: &Application, provider_message_id: &str) -> MailLog {
    let id = provider_message_id.to_owned();
    app.scope(async move || mail_log(&id).await).await.unwrap()
}

async fn log_events(app: &Application, log: &MailLog) -> (MailLog, Vec<MailTrackingEvent>) {
    let log = log.clone();
    app.scope(async move || Ok::<_, laravel::Error>((fresh(&log).await?, events(&log).await?)))
        .await
        .unwrap()
}

#[tokio::test]
async fn webhook_route_answers_503_and_404() {
    let off = app("webhook-off", &[]);
    off.post("/webhooks/mail/ses")
        .json(json!({}))
        .await
        .assert_status(503)
        .assert_json(json!({"message": "Tracking disabled"}));
    let on = app("webhook-on", &[("LARAVEL_MAIL_TRACKING_ENABLED", "true")]);
    on.post("/webhooks/mail/ses")
        .json(json!({}))
        .await
        .assert_status(404)
        .assert_json(json!({"message": "Provider not enabled"}));
    on.post("/webhooks/mail/acme")
        .json(json!({}))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn processes_ses_notifications() {
    let app = tracking_app("ses", &[]).await;
    let log = with_log(&app, "ses-1").await;
    let notification = |message: Value, id: &str| json!({"Type": "Notification", "MessageId": id, "Message": message.to_string()});
    app.post("/webhooks/mail/ses")
        .json(notification(
            json!({"notificationType": "Delivery", "mail": {"messageId": "ses-1", "timestamp": "2026-01-01T10:00:00.000Z"}, "delivery": {"recipients": ["user@example.com"]}}),
            "n1",
        ))
        .await
        .assert_ok()
        .assert_json(json!({"message": "OK"}));
    app.post("/webhooks/mail/ses")
        .json(notification(
            json!({"notificationType": "Bounce", "mail": {"messageId": "ses-1"}, "bounce": {"bounceType": "Permanent", "bounceSubType": "General", "bouncedRecipients": [{"emailAddress": "user@example.com"}]}}),
            "n2",
        ))
        .await
        .assert_ok();
    app.post("/webhooks/mail/ses")
        .json(notification(
            json!({"eventType": "Complaint", "mail": {"messageId": "ses-1"}, "complaint": {"complainedRecipients": [{"emailAddress": "user@example.com"}]}}),
            "n3",
        ))
        .await
        .assert_ok();
    // Unknown message ids and payloads without `Type` are ignored / rejected.
    app.post("/webhooks/mail/ses")
        .json(notification(
            json!({"notificationType": "Delivery", "mail": {"messageId": "nope"}}),
            "n4",
        ))
        .await
        .assert_ok();
    app.post("/webhooks/mail/ses")
        .json(json!({"foo": "bar"}))
        .await
        .assert_status(403);

    let (log, events) = log_events(&app, &log).await;
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].kind, TrackingEventType::Delivered);
    assert_eq!(events[0].recipient.as_deref(), Some("user@example.com"));
    assert_eq!(events[0].provider_event_id.as_deref(), Some("n1"));
    assert_eq!(
        events[0].occurred_at.unwrap().to_string(),
        "2026-01-01T10:00:00Z"
    );
    assert_eq!(events[1].bounce_type.as_deref(), Some("Permanent/General"));
    assert_eq!(events[2].kind, TrackingEventType::Complained);
    assert_eq!(log.status, MailStatus::Complained);
}

#[tokio::test]
async fn ses_subscription_confirmation_is_accepted() {
    let app = tracking_app("ses-subscribe", &[]).await;
    app.post("/webhooks/mail/ses")
        .json(json!({"Type": "SubscriptionConfirmation", "SubscribeURL": "http://127.0.0.1:9/confirm"}))
        .await
        .assert_ok();
}

const SNS_CERT: &str = include_str!("fixtures/sns-cert.pem");
const SNS_KEY: &[u8] = include_bytes!("fixtures/sns-key.der");

fn signed_sns(mut payload: Value) -> Value {
    let canonical = canonical_message(&payload).unwrap();
    let key = signature::RsaKeyPair::from_pkcs8(SNS_KEY).unwrap();
    let mut sig = vec![0; key.public().modulus_len()];
    key.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        canonical.as_bytes(),
        &mut sig,
    )
    .unwrap();
    payload["Signature"] = json!(BASE64.encode(sig));
    payload
}

#[tokio::test]
async fn verifies_sns_signatures_when_enabled() {
    tracking_app(
        "ses-verify",
        &[("LARAVEL_MAIL_SES_VERIFY_SIGNATURE", "true")],
    )
    .await
    .scope(async || {
        let http = client::fake().with("https://sns.us-east-1.amazonaws.com/*", SNS_CERT);
        let cfg = laravel_rust_mail::config();
        let headers = HeaderMap::new();
        let base = json!({
            "Type": "Notification",
            "MessageId": "n1",
            "TopicArn": "arn:aws:sns:us-east-1:1:mail",
            "Message": "{}",
            "Timestamp": "2026-01-01T00:00:00.000Z",
            "SignatureVersion": "2",
            "SigningCertURL": "https://sns.us-east-1.amazonaws.com/SimpleNotificationService.pem",
        });
        let valid = signed_sns(base.clone());
        assert!(validate_webhook(&cfg, "ses", &headers, b"", &valid).await);

        let mut tampered = valid.clone();
        tampered["Message"] = json!("{\"x\":1}");
        assert!(!validate_webhook(&cfg, "ses", &headers, b"", &tampered).await);

        assert!(
            !validate_webhook(&cfg, "ses", &headers, b"", &base).await,
            "missing signature"
        );

        let mut evil = base.clone();
        evil["SigningCertURL"] = json!("https://evil.test/cert.pem");
        assert!(!validate_webhook(&cfg, "ses", &headers, b"", &signed_sns(evil)).await);
        http.assert_sent_count(2);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    assert!(is_valid_cert_url(
        "https://sns.eu-west-1.amazonaws.com/x.pem"
    ));
    assert!(is_valid_cert_url(
        "https://sns.cn-north-1.amazonaws.com.cn/x.pem"
    ));
    assert!(!is_valid_cert_url(
        "http://sns.us-east-1.amazonaws.com/x.pem"
    ));
    assert!(!is_valid_cert_url(
        "https://sns.us-east-1.amazonaws.com.evil.test/x.pem"
    ));
}

#[tokio::test]
async fn processes_sendgrid_events_in_batches() {
    let app = tracking_app("sendgrid", &[]).await;
    let log = with_log(&app, "sg-1").await;
    app.post("/webhooks/mail/sendgrid")
        .json(json!([
            {"event": "delivered", "sg_message_id": "sg-1.filter0001", "sg_event_id": "a", "email": "user@example.com", "timestamp": 1_767_225_600},
            {"event": "bounce", "sg_message_id": "sg-1.filter0001", "sg_event_id": "b", "type": "bounce"},
            {"event": "open", "sg_message_id": "sg-1.f", "sg_event_id": "c"},
            {"event": "click", "sg_message_id": "sg-1.f", "sg_event_id": "d", "url": "https://acme.test"},
            {"event": "processed", "sg_message_id": "sg-1.f", "sg_event_id": "e"}
        ]))
        .await
        .assert_ok();
    app.post("/webhooks/mail/sendgrid")
        .json(json!({"event": "deferred", "sg_message_id": "sg-1.f", "sg_event_id": "f"}))
        .await
        .assert_ok();
    let (log, events) = log_events(&app, &log).await;
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds.len(), 5);
    assert!(kinds.contains(&TrackingEventType::Deferred));
    let delivered = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Delivered)
        .unwrap();
    assert_eq!(delivered.occurred_at.unwrap().as_second(), 1_767_225_600);
    let click = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Clicked)
        .unwrap();
    assert_eq!(click.url.as_deref(), Some("https://acme.test"));
    assert_eq!(log.status, MailStatus::Bounced);
}

#[tokio::test]
async fn verifies_sendgrid_ecdsa_signatures() {
    let rng = SystemRandom::new();
    let pkcs8 =
        signature::EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .unwrap();
    let pair = signature::EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        pkcs8.as_ref(),
        &rng,
    )
    .unwrap();
    let mut spki = hex::decode("3059301306072a8648ce3d020106082a8648ce3d030107034200").unwrap();
    spki.extend_from_slice(signature::KeyPair::public_key(&pair).as_ref());
    let key = BASE64.encode(spki);
    let app = tracking_app(
        "sendgrid-sig",
        &[("LARAVEL_MAIL_SENDGRID_VERIFICATION_KEY", &key)],
    )
    .await;
    let log = with_log(&app, "sg-1").await;
    let body =
        json!([{"event": "delivered", "sg_message_id": "sg-1.x", "sg_event_id": "a"}]).to_string();
    let timestamp = Timestamp::now().as_second().to_string();
    let mut signed = timestamp.clone().into_bytes();
    signed.extend_from_slice(body.as_bytes());
    let sig = BASE64.encode(pair.sign(&rng, &signed).unwrap().as_ref());

    app.post("/webhooks/mail/sendgrid")
        .header("content-type", "application/json")
        .body(body.clone())
        .await
        .assert_status(403);
    app.post("/webhooks/mail/sendgrid")
        .header("content-type", "application/json")
        .header(
            "x-twilio-email-event-webhook-signature",
            BASE64.encode("forged"),
        )
        .header("x-twilio-email-event-webhook-timestamp", timestamp.clone())
        .body(body.clone())
        .await
        .assert_status(403);
    app.post("/webhooks/mail/sendgrid")
        .header("content-type", "application/json")
        .header("x-twilio-email-event-webhook-signature", sig)
        .header("x-twilio-email-event-webhook-timestamp", timestamp)
        .body(body)
        .await
        .assert_ok();
    assert_eq!(log_events(&app, &log).await.1.len(), 1);
}

#[tokio::test]
async fn processes_postmark_events() {
    let app = tracking_app("postmark", &[]).await;
    let log = with_log(&app, "pm-1").await;
    for payload in [
        json!({"RecordType": "Delivery", "MessageID": "pm-1", "Recipient": "user@example.com", "DeliveredAt": "2026-01-01T10:00:00Z"}),
        json!({"RecordType": "Bounce", "MessageID": "pm-1", "Email": "user@example.com", "Type": "HardBounce", "TypeCode": 1, "BouncedAt": "2026-01-01T10:01:00Z"}),
        json!({"RecordType": "Open", "MessageID": "pm-1", "ReceivedAt": "2026-01-01T10:02:00Z"}),
        json!({"RecordType": "Click", "MessageID": "pm-1", "OriginalLink": "https://acme.test", "ReceivedAt": "2026-01-01T10:03:00Z"}),
        json!({"RecordType": "SpamComplaint", "MessageID": "pm-1", "Email": "user@example.com"}),
    ] {
        app.post("/webhooks/mail/postmark")
            .json(payload)
            .await
            .assert_ok();
    }
    let (log, events) = log_events(&app, &log).await;
    assert_eq!(events.len(), 5);
    let bounce = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Bounced)
        .unwrap();
    assert_eq!(bounce.bounce_type.as_deref(), Some("HardBounce/1"));
    assert_eq!(bounce.provider_event_id.as_deref(), Some("pm-1-Bounce"));
    assert_eq!(bounce.recipient.as_deref(), Some("user@example.com"));
    let click = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Clicked)
        .unwrap();
    assert_eq!(click.url.as_deref(), Some("https://acme.test"));
    assert_eq!(log.status, MailStatus::Complained);
}

#[tokio::test]
async fn checks_postmark_basic_auth_when_configured() {
    let app = tracking_app(
        "postmark-auth",
        &[
            ("LARAVEL_MAIL_POSTMARK_WEBHOOK_USERNAME", "hook"),
            ("LARAVEL_MAIL_POSTMARK_WEBHOOK_PASSWORD", "s3cret"),
        ],
    )
    .await;
    let payload = json!({"RecordType": "Delivery", "MessageID": "x"});
    app.post("/webhooks/mail/postmark")
        .json(payload.clone())
        .await
        .assert_status(403);
    app.post("/webhooks/mail/postmark")
        .header(
            "authorization",
            format!("Basic {}", BASE64.encode("hook:wrong")),
        )
        .json(payload.clone())
        .await
        .assert_status(403);
    app.post("/webhooks/mail/postmark")
        .header(
            "authorization",
            format!("Basic {}", BASE64.encode("hook:s3cret")),
        )
        .json(payload)
        .await
        .assert_ok();
}

fn mailgun_signature(key: &str, timestamp: &str, token: &str) -> String {
    hex::encode(
        hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes()),
            format!("{timestamp}{token}").as_bytes(),
        )
        .as_ref(),
    )
}

#[tokio::test]
async fn processes_mailgun_events() {
    let app = tracking_app("mailgun", &[]).await;
    let log = with_log(&app, "<mg-1@acme.test>").await;
    let event = |data: Value| json!({"event-data": data});
    for payload in [
        event(
            json!({"id": "a", "event": "delivered", "timestamp": 1_767_225_600.5, "recipient": "user@example.com", "message": {"headers": {"message-id": "mg-1@acme.test"}}}),
        ),
        event(
            json!({"id": "b", "event": "failed", "severity": "permanent", "reason": "bounce", "recipient": "user@example.com", "message": {"headers": {"message-id": "mg-1@acme.test"}}}),
        ),
        event(
            json!({"id": "c", "event": "opened", "message": {"headers": {"message-id": "mg-1@acme.test"}}}),
        ),
        event(
            json!({"id": "d", "event": "clicked", "url": "https://acme.test", "message": {"headers": {"message-id": "mg-1@acme.test"}}}),
        ),
        event(
            json!({"id": "e", "event": "complained", "message": {"headers": {"message-id": "mg-1@acme.test"}}}),
        ),
    ] {
        app.post("/webhooks/mail/mailgun")
            .json(payload)
            .await
            .assert_ok();
    }
    let (log, events) = log_events(&app, &log).await;
    assert_eq!(events.len(), 5);
    let bounce = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Bounced)
        .unwrap();
    assert_eq!(bounce.bounce_type.as_deref(), Some("permanent/bounce"));
    let delivered = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Delivered)
        .unwrap();
    assert_eq!(
        delivered.occurred_at.unwrap().as_millisecond(),
        1_767_225_600_500
    );
    assert_eq!(log.status, MailStatus::Complained);
}

#[tokio::test]
async fn verifies_mailgun_signatures_when_configured() {
    let app = tracking_app(
        "mailgun-sig",
        &[("LARAVEL_MAIL_MAILGUN_SIGNING_KEY", "mg-key")],
    )
    .await;
    let log = with_log(&app, "mg-1").await;
    let timestamp = Timestamp::now().as_second().to_string();
    let data =
        json!({"id": "a", "event": "delivered", "message": {"headers": {"message-id": "mg-1"}}});
    let valid = json!({"signature": {"timestamp": timestamp, "token": "tok", "signature": mailgun_signature("mg-key", &timestamp, "tok")}, "event-data": data});
    let invalid = json!({"signature": {"timestamp": timestamp, "token": "tok", "signature": "00"}, "event-data": data});
    app.post("/webhooks/mail/mailgun")
        .json(invalid)
        .await
        .assert_status(403)
        .assert_json(json!({"message": "Invalid signature"}));
    app.post("/webhooks/mail/mailgun")
        .json(valid)
        .await
        .assert_ok();
    assert_eq!(log_events(&app, &log).await.1.len(), 1);
}

#[tokio::test]
async fn processes_resend_events() {
    let app = tracking_app("resend-log", &[]).await;
    let log = with_log(&app, "rs-1").await;
    let mut n = 0;
    for (kind, extra) in [
        ("email.delivered", json!({"to": ["user@example.com"]})),
        (
            "email.bounced",
            json!({"to": ["user@example.com"], "bounce_type": "hard"}),
        ),
        ("email.opened", json!({})),
        (
            "email.clicked",
            json!({"click": {"link": "https://acme.test"}}),
        ),
        ("email.delivery_delayed", json!({})),
        ("email.complained", json!({"to": ["user@example.com"]})),
        ("email.sent", json!({})),
    ] {
        n += 1;
        let mut data = json!({"email_id": "rs-1", "created_at": "2026-01-01T10:00:00.000Z"});
        data.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        app.post("/webhooks/mail/resend")
            .header("svix-id", format!("msg_{n}"))
            .json(json!({"type": kind, "data": data}))
            .await
            .assert_ok();
    }
    app.post("/webhooks/mail/resend")
        .json(json!({"type": "email.delivered", "data": {"email_id": "unknown"}}))
        .await
        .assert_ok();
    let (log, events) = log_events(&app, &log).await;
    assert_eq!(events.len(), 6);
    let bounce = events
        .iter()
        .find(|e| e.kind == TrackingEventType::Bounced)
        .unwrap();
    assert_eq!(bounce.bounce_type.as_deref(), Some("hard"));
    assert_eq!(bounce.provider_event_id.as_deref(), Some("msg_2"));
    assert!(events.iter().any(|e| e.kind == TrackingEventType::Deferred));
    assert_eq!(log.status, MailStatus::Complained);
}

#[tokio::test]
async fn verifies_resend_svix_signatures_when_configured() {
    let secret = format!("whsec_{}", BASE64.encode(b"resend-secret-key"));
    let app = tracking_app(
        "resend-sig",
        &[("LARAVEL_MAIL_RESEND_SIGNING_SECRET", &secret)],
    )
    .await;
    let log = with_log(&app, "rs-1").await;
    let body = json!({"type": "email.delivered", "data": {"email_id": "rs-1"}}).to_string();
    let timestamp = Timestamp::now().as_second().to_string();
    let tag = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, b"resend-secret-key"),
        format!("msg_1.{timestamp}.{body}").as_bytes(),
    );
    app.post("/webhooks/mail/resend")
        .header("content-type", "application/json")
        .body(body.clone())
        .await
        .assert_status(403);
    app.post("/webhooks/mail/resend")
        .header("content-type", "application/json")
        .header("svix-id", "msg_1")
        .header("svix-timestamp", timestamp)
        .header(
            "svix-signature",
            format!("v1,{}", BASE64.encode(tag.as_ref())),
        )
        .body(body)
        .await
        .assert_ok();
    assert_eq!(log_events(&app, &log).await.1.len(), 1);
}

#[tokio::test]
async fn webhooks_are_idempotent_per_provider_event_id() {
    let app = tracking_app("idempotent", &[]).await;
    let log = with_log(&app, "sg-1").await;
    let delivered = json!({"event": "delivered", "sg_message_id": "sg-1", "sg_event_id": "same"});
    app.post("/webhooks/mail/sendgrid")
        .json(delivered.clone())
        .await
        .assert_ok();
    app.post("/webhooks/mail/sendgrid")
        .json(delivered)
        .await
        .assert_ok();
    app.post("/webhooks/mail/sendgrid")
        .json(json!({"event": "open", "sg_message_id": "sg-1", "sg_event_id": "other"}))
        .await
        .assert_ok();
    assert_eq!(log_events(&app, &log).await.1.len(), 2);
}

#[tokio::test]
async fn bounce_webhook_suppresses_the_recipient() {
    let app = tracking_app(
        "webhook-suppress",
        &[("LARAVEL_MAIL_SUPPRESSION_ENABLED", "true")],
    )
    .await;
    with_log(&app, "pm-1").await;
    app.post("/webhooks/mail/postmark")
        .json(json!({"RecordType": "Bounce", "MessageID": "pm-1", "Email": "user@example.com", "Type": "HardBounce", "TypeCode": 1}))
        .await
        .assert_ok();
    // `HardBounce/1` doesn't read as permanent (PHP checks `Permanent*`/`permanent*`/`hard`).
    app.post("/webhooks/mail/mailgun")
        .json(json!({"event-data": {"id": "x", "event": "failed", "severity": "permanent", "recipient": "user@example.com", "message": {"headers": {"message-id": "pm-1"}}}}))
        .await
        .assert_ok();
    app.scope(async || {
        let row = MailSuppression::first_where(MailSuppression::email.eq("user@example.com"))
            .await?
            .unwrap();
        assert_eq!(row.reason, SuppressionReason::HardBounce);
        assert_eq!(row.provider.as_deref(), Some("mailgun"));
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

// ---- Templates ----

#[tokio::test]
async fn renders_placeholders() {
    let data = data(json!({"name": "<Ann>", "user": {"city": "Rio"}, "n": 3}));
    assert_eq!(render_string("Hi {{ $name }}!", &data), "Hi &lt;Ann&gt;!");
    assert_eq!(render_string("Hi {!! $name !!}", &data), "Hi <Ann>");
    assert_eq!(
        render_string("{{ user.city }} {{$n}} [{{ $missing }}]", &data),
        "Rio 3 []"
    );
}

#[tokio::test]
async fn versions_templates_on_create_and_content_changes() {
    app("versions", &[])
        .scope(async || {
            let mut t = template("welcome").await?;
            let versions = t.versions().await?;
            assert_eq!(versions.len(), 1);
            assert_eq!(versions[0].version_number, 1);
            assert_eq!(versions[0].change_note.as_deref(), Some("Initial version"));
            assert_eq!(
                versions[0].text_body.as_ref().unwrap().get("en"),
                Some("Hello {{ $name }}")
            );

            update!(t {
                name: "Renamed".to_owned()
            })
            .await?;
            assert_eq!(t.versions().await?.len(), 1);

            update!(t {
                subject: Translations::from([("en", "New subject")])
            })
            .await?;
            update!(t {
                html_body: Translations::from([("en", "<p>New</p>")])
            })
            .await?;
            let versions = t.versions().await?;
            assert_eq!(
                versions
                    .iter()
                    .map(|v| v.version_number)
                    .collect::<Vec<_>>(),
                vec![1, 2, 3]
            );
            assert_eq!(versions[2].html_body.get("en"), Some("<p>New</p>"));
            assert_eq!(MailTemplateVersion::query().count().await?, 3);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn template_content_falls_back_between_locales() {
    app("template-locales", &[("APP_LOCALE", "pt_BR")])
        .scope(async || {
            let t = template("welcome").await?;
            assert_eq!(t.subject_for(None), "Bem-vindo {{ $name }}");
            assert_eq!(t.subject_for(Some("en")), "Welcome {{ $name }}");
            assert_eq!(t.html_body_for(Some("fr")), "<p>Hello {{ $name }}</p>");
            assert_eq!(t.text_body_for(None), "Hello {{ $name }}");
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn previews_templates_with_examples_layout_and_locale() {
    app("preview-action", &[("LARAVEL_MAIL_INLINE_CSS", "false")])
        .scope(async || {
            let mut t = template("welcome").await?;
            let preview = t.preview(&Map::new(), None)?;
            assert_eq!(preview.subject, "Welcome World");
            assert_eq!(preview.html, "<p>Hello World</p>");
            assert_eq!(preview.text.as_deref(), Some("Hello World"));

            let preview = t.preview(&data(json!({"name": "Ann"})), Some("pt_BR"))?;
            assert_eq!(preview.subject, "Bem-vindo Ann");
            assert_eq!(preview.html, "<p>Olá Ann</p>");

            update!(t {
                layout: Some("<main>{!! $slot !!}</main>".to_owned()),
                text_body: None,
            })
            .await?;
            let preview = t.preview(&Map::new(), None)?;
            assert_eq!(preview.html, "<main><p>Hello World</p></main>");
            assert_eq!(preview.text, None);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn inlines_css_unless_disabled() {
    let html = |name: &'static str, env: &'static [(&'static str, &'static str)]| async move {
        app(name, env)
            .scope(async || {
                let mut t = template("styled").await?;
                update!(t {
                    html_body: Translations::from([("en", "<html><head><style>p { color: red; }</style></head><body><p>Hi</p></body></html>")]),
                })
                .await?;
                Ok::<_, laravel::Error>(t.preview(&Map::new(), None)?.html)
            })
            .await
            .unwrap()
    };
    let inlined = html("css-on", &[]).await;
    assert!(
        inlined.contains(r#"<p style="color: red;">Hi</p>"#),
        "{inlined}"
    );
    let raw = html("css-off", &[("LARAVEL_MAIL_INLINE_CSS", "false")]).await;
    assert!(raw.contains("<p>Hi</p>") && raw.contains("<style>"));
}

#[tokio::test]
async fn template_mail_renders_sends_and_links_the_log() {
    app("template-mail", &[("LARAVEL_MAIL_INLINE_CSS", "false")])
        .scope(async || {
            let fake = mail::fake();
            let t = template("welcome").await?;
            let mail = TemplateMail::load("welcome", data(json!({"name": "Ann"}))).await?;
            assert_eq!(mail.template().map(|t| t.id), Some(t.id));
            let log = to("ann@example.com").send(mail).await?.log().unwrap();
            let sent = &fake.sent::<Message>()[0];
            assert_eq!(sent.subject(), "Welcome Ann");
            assert_eq!(sent.html(), Some("<p>Hello Ann</p>"));
            assert_eq!(sent.text(), Some("Hello Ann"));
            assert_eq!(fresh(&log).await?.mail_template_id, Some(t.id));
            assert_eq!(
                fresh(&log).await?.template().await?.map(|x| x.key),
                Some("welcome".to_owned())
            );

            let plain = to("ann@example.com")
                .send(Message::new().text("x"))
                .await?
                .log()
                .unwrap();
            assert_eq!(fresh(&plain).await?.mail_template_id, None);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn template_mail_respects_locale_activity_and_switch() {
    app("template-rules", &[("LARAVEL_MAIL_INLINE_CSS", "false")])
        .scope(async || {
            let mut t = template("welcome").await?;
            let mail = TemplateMail::load("welcome", data(json!({"name": "Ann"})))
                .await?
                .locale("pt_BR");
            let email = mail::render(mail)?;
            assert_eq!(email.subject(), "Bem-vindo Ann");

            update!(t { is_active: false }).await?;
            assert!(
                TemplateMail::load("welcome", Map::new())
                    .await?
                    .template()
                    .is_none()
            );
            let fallback = mail::render(
                TemplateMail::load("welcome", Map::new())
                    .await?
                    .to("a@example.com"),
            )?;
            assert_eq!(fallback.subject(), "");

            let injected = TemplateMail::new("whatever", data(json!({"name": "Bo"})))
                .use_template(t.clone())
                .to("a@example.com");
            assert_eq!(mail::render(injected)?.subject(), "Welcome Bo");
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
    app(
        "templates-off",
        &[("LARAVEL_MAIL_TEMPLATES_ENABLED", "false")],
    )
    .scope(async || {
        template("welcome").await?;
        assert!(
            TemplateMail::load("welcome", Map::new())
                .await?
                .template()
                .is_none()
        );
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn adds_list_unsubscribe_headers_when_enabled() {
    app(
        "unsubscribe",
        &[
            ("LARAVEL_MAIL_UNSUBSCRIBE_ENABLED", "true"),
            ("LARAVEL_MAIL_UNSUBSCRIBE_URL", "https://acme.test/unsubscribe?email={email}"),
            ("LARAVEL_MAIL_UNSUBSCRIBE_MAILTO", "unsubscribe@acme.test"),
        ],
    )
    .scope(async || {
        template("welcome").await?;
        let email = mail::render(TemplateMail::load("welcome", Map::new()).await?.to("a+b@example.com"))?;
        let header = |name: &str| email.headers().iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
        assert_eq!(
            header("List-Unsubscribe").as_deref(),
            Some("<https://acme.test/unsubscribe?email=a%2Bb%40example.com>, <mailto:unsubscribe@acme.test?subject=unsubscribe>")
        );
        assert_eq!(header("List-Unsubscribe-Post").as_deref(), Some("List-Unsubscribe=One-Click"));
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app("unsubscribe-off", &[])
        .scope(async || {
            template("welcome").await?;
            let email = mail::render(
                TemplateMail::load("welcome", Map::new())
                    .await?
                    .to("a@example.com"),
            )?;
            assert!(
                email
                    .headers()
                    .iter()
                    .all(|(n, _)| !n.starts_with("List-Unsubscribe"))
            );
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn send_template_is_the_template_channel() {
    app("channel", &[("LARAVEL_MAIL_INLINE_CSS", "false")])
        .scope(async || {
            let fake = mail::fake();
            template("welcome").await?;
            send_template(
                "welcome",
                "ann@example.com",
                data(json!({"name": "Ann"})),
                Some("pt_BR"),
            )
            .await?;
            let sent = &fake.sent::<Message>()[0];
            assert!(sent.has_to("ann@example.com"));
            assert_eq!(sent.subject(), "Bem-vindo Ann");
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

// ---- Previews ----

#[tokio::test]
async fn preview_routes_render_logs_and_templates() {
    let app = app(
        "preview",
        &[
            ("LARAVEL_MAIL_PREVIEW_ENABLED", "true"),
            ("LARAVEL_MAIL_INLINE_CSS", "false"),
        ],
    );
    let (log_url, empty_url, template_url, missing) = app
        .scope(async || {
            let log = mail_log("m-1").await?;
            let empty = create!(MailLog {
                subject: Some("x".to_owned())
            })
            .await?;
            let t = template("welcome").await?;
            let missing = laravel::url::signed_route(
                laravel_rust_mail::show_mail_log,
                laravel::str::uuid7().to_string(),
            )?;
            Ok::<_, laravel::Error>((
                log.preview_url()?.unwrap(),
                empty.preview_url()?.unwrap(),
                t.preview_url()?.unwrap(),
                missing,
            ))
        })
        .await
        .unwrap();
    app.get(&log_url)
        .await
        .assert_ok()
        .assert_see("<p>Hello</p>");
    app.get(&empty_url)
        .await
        .assert_ok()
        .assert_see("No HTML body available.");
    app.get(&template_url)
        .await
        .assert_ok()
        .assert_see("<p>Hello World</p>");
    app.get(format!("{template_url}&locale=pt_BR"))
        .await
        .assert_status(403);
    app.get(&missing).await.assert_status(404);
    app.get(format!("{log_url}x")).await.assert_status(403);
    app.get(log_url.split('?').next().unwrap())
        .await
        .assert_status(403);
}

#[tokio::test]
async fn preview_is_404_when_disabled_and_open_when_unsigned() {
    let off = app("preview-off", &[]);
    let id = off
        .scope(async || {
            let log = mail_log("m-1").await?;
            assert_eq!(log.preview_url()?, None);
            Ok::<_, laravel::Error>(log.id)
        })
        .await
        .unwrap();
    off.get(format!("/mail/preview/mail-log/{id}"))
        .await
        .assert_status(404);

    let open = app(
        "preview-open",
        &[
            ("LARAVEL_MAIL_PREVIEW_ENABLED", "true"),
            ("LARAVEL_MAIL_PREVIEW_SIGNED_URLS", "false"),
        ],
    );
    let id = open
        .scope(async || Ok::<_, laravel::Error>(mail_log("m-1").await?.id))
        .await
        .unwrap();
    open.get(format!("/mail/preview/mail-log/{id}"))
        .await
        .assert_ok()
        .assert_see("<p>Hello</p>");
    open.get("/mail/preview/mail-log/not-a-uuid")
        .await
        .assert_status(404);
}

// ---- Resend and retry ----

#[tokio::test]
async fn resends_a_logged_email() {
    app("resend-log", &[])
        .scope(async || {
            let fake = mail::fake();
            let log = create!(MailLog {
                mailer: Some("log".to_owned()),
                subject: Some("Again".to_owned()),
                from: address("shop@example.com"),
                to: address("a@example.com"),
                cc: address("c@example.com"),
                bcc: address("b@example.com"),
                html_body: Some("<p>Again</p>".to_owned()),
                text_body: Some("Again".to_owned()),
                status: MailStatus::Failed,
            })
            .await?;
            assert!(resend(&log).await?.is_sent());
            let sent = fake.sent::<Message>();
            assert_eq!(sent.len(), 1);
            assert!(
                sent[0].has_to("a@example.com")
                    && sent[0].has_cc("c@example.com")
                    && sent[0].has_bcc("b@example.com")
            );
            assert_eq!(sent[0].subject(), "Again");
            assert_eq!(sent[0].html(), Some("<p>Again</p>"));
            assert_eq!(sent[0].from().email(), "shop@example.com");
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

async fn failed_log() -> laravel::Result<MailLog> {
    create!(MailLog {
        subject: Some("Oops".to_owned()),
        to: address("a@example.com"),
        text_body: Some("x".to_owned()),
        status: MailStatus::Failed,
    })
    .await
}

#[tokio::test]
async fn retries_failed_emails_up_to_the_limit() {
    app(
        "retry",
        &[
            ("LARAVEL_MAIL_RETRY_ENABLED", "true"),
            ("LARAVEL_MAIL_RETRY_MAX_ATTEMPTS", "2"),
        ],
    )
    .scope(async || {
        let fake = mail::fake();
        let mut log = failed_log().await?;
        assert!(retry(&mut log).await?);
        assert_eq!(log.status, MailStatus::Pending);
        assert_eq!(log.meta("retry_count"), Some(&json!(1)));
        assert!(log.meta("last_retry_at").is_some());
        assert!(retry(&mut log).await?);
        assert!(!retry(&mut log).await?);
        fake.assert_sent_times::<Message>(2);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app("retry-off", &[])
        .scope(async || {
            let mut log = failed_log().await?;
            assert!(!retry(&mut log).await?);
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn retry_command_skips_hard_bounces() {
    let app = app("retry-command", &[("LARAVEL_MAIL_RETRY_ENABLED", "true")]);
    app.scope(async || {
        failed_log().await?;
        let mut hard = create!(MailLog {
            to: address("h@example.com"),
            text_body: Some("x".to_owned()),
            status: MailStatus::Bounced
        })
        .await?;
        let soft = create!(MailLog {
            to: address("s@example.com"),
            text_body: Some("x".to_owned()),
            status: MailStatus::Bounced
        })
        .await?;
        let details = |kind: &str| laravel_rust_mail::EventDetails {
            bounce_type: Some(kind.into()),
            ..Default::default()
        };
        record(
            &mut hard,
            TrackingEventType::Bounced,
            TrackingProvider::Ses,
            details("Permanent/General"),
        )
        .await?;
        let mut soft = soft;
        record(
            &mut soft,
            TrackingEventType::Bounced,
            TrackingProvider::Ses,
            details("Transient/General"),
        )
        .await?;
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app.command("mail:retry")
        .await
        .assert_successful()
        .assert_error_output_contains("Retried 1 email(s), skipped 0.");
    app.command("mail:retry --status=bounced")
        .await
        .assert_successful()
        .assert_error_output_contains("Retried 1 email(s), skipped 1.");
    app.command("mail:retry --status=bounced --hours=0")
        .await
        .assert_error_output_contains("No emails to retry.");

    let off = crate::app("retry-command-off", &[]);
    off.command("mail:retry")
        .await
        .assert_successful()
        .assert_error_output_contains("Mail retry is disabled.");
}

// ---- Prune ----

async fn old_log(status: MailStatus, days: i64) -> laravel::Result<MailLog> {
    create!(MailLog {
        subject: Some("old".to_owned()),
        status,
        created_at: ago(days)
    })
    .await
}

#[tokio::test]
async fn prunes_old_logs() {
    let app = app("prune", &[]);
    app.scope(async || {
        old_log(MailStatus::Sent, 40).await?;
        old_log(MailStatus::Sent, 10).await?;
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app.command("mail:prune")
        .await
        .assert_successful()
        .assert_error_output_contains("Pruned 1 mail log(s) older than 30 days.");
    app.command("mail:prune")
        .await
        .assert_error_output_contains("No mail logs to prune.");
    app.command("mail:prune --days=5")
        .await
        .assert_error_output_contains("Pruned 1 mail log(s) older than 5 days.");

    let off = crate::app("prune-off", &[("LARAVEL_MAIL_PRUNE_ENABLED", "false")]);
    off.command("mail:prune")
        .await
        .assert_error_output_contains("Mail log pruning is disabled.");
}

#[tokio::test]
async fn prunes_per_status_policy() {
    let app = app(
        "prune-policies",
        &[("LARAVEL_MAIL_PRUNE_POLICIES", "delivered:10,bounced:60")],
    );
    app.scope(async || {
        old_log(MailStatus::Delivered, 20).await?;
        old_log(MailStatus::Bounced, 20).await?;
        old_log(MailStatus::Bounced, 70).await?;
        old_log(MailStatus::Sent, 400).await?;
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app.command("mail:prune")
        .await
        .assert_error_output_contains("Pruned 1 'bounced' mail log(s) older than 60 days.")
        .assert_error_output_contains("Pruned 1 'delivered' mail log(s) older than 10 days.");
    app.scope(async || {
        assert_eq!(MailLog::query().count().await?, 2);
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

// ---- Commands ----

#[tokio::test]
async fn send_test_command_sends_with_example_and_custom_data() {
    let app = app("send-test", &[("LARAVEL_MAIL_INLINE_CSS", "false")]);
    app.scope(async || {
        template("welcome").await?;
        let mut inactive = template("inactive").await?;
        update!(inactive { is_active: false }).await?;
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app.command("mail:send-test welcome ann@example.com")
        .await
        .assert_successful()
        .assert_error_output_contains(
            "Test email sent to ann@example.com using template 'welcome'.",
        );
    app.command(r#"mail:send-test welcome bo@example.com --data='{"name":"Bo"}'  --locale=pt_BR"#)
        .await
        .assert_successful();
    app.command("mail:send-test missing ann@example.com")
        .await
        .assert_failed();
    app.command("mail:send-test inactive ann@example.com")
        .await
        .assert_failed();
    app.scope(async || {
        let subjects: Vec<Option<String>> = MailLog::query()
            .order_by(MailLog::created_at.asc())
            .pluck(MailLog::subject)
            .await?;
        assert_eq!(
            subjects,
            vec![
                Some("Welcome World".to_owned()),
                Some("Bem-vindo Bo".to_owned())
            ]
        );
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn templates_command_lists_templates() {
    let app = app("templates-command", &[]);
    app.command("mail:templates")
        .await
        .assert_successful()
        .assert_error_output_contains("No templates found.");
    app.scope(async || template("welcome").await.map(drop))
        .await
        .unwrap();
    app.command("mail:templates")
        .await
        .assert_successful()
        .assert_output_contains("welcome")
        .assert_output_contains("en, pt_BR")
        .assert_output_contains("Yes");
}

// ---- Stats and campaigns ----

async fn tracked(
    status: MailStatus,
    tags: &[&str],
    opened: bool,
    clicked: Option<&str>,
) -> laravel::Result<MailLog> {
    let mut log = create!(MailLog {
        subject: Some("c".to_owned()),
        status,
        tags: (!tags.is_empty()).then(|| Json(tags.iter().map(|t| (*t).to_owned()).collect())),
    })
    .await?;
    if opened {
        record(
            &mut log,
            TrackingEventType::Opened,
            TrackingProvider::Pixel,
            Default::default(),
        )
        .await?;
    }
    if let Some(url) = clicked {
        let details = laravel_rust_mail::EventDetails {
            url: Some(url.to_owned()),
            occurred_at: Some(Timestamp::now()),
            ..Default::default()
        };
        record(
            &mut log,
            TrackingEventType::Clicked,
            TrackingProvider::Pixel,
            details,
        )
        .await?;
    }
    // Recording moves the status; put the wanted one back.
    update!(log { status }).await?;
    Ok(log)
}

#[tokio::test]
async fn computes_mail_stats() {
    app("stats", &[])
        .scope(async || {
            let stats = MailStats::last_days(7);
            assert_eq!(stats.delivery_rate().await?, 0.0);
            tracked(MailStatus::Delivered, &[], true, None).await?;
            tracked(MailStatus::Delivered, &[], true, Some("https://a.test")).await?;
            tracked(MailStatus::Bounced, &[], false, None).await?;
            tracked(MailStatus::Pending, &[], false, None).await?;
            let stats = MailStats::last_days(7);
            assert_eq!(stats.sent().await?, 3);
            assert_eq!(stats.delivered().await?, 2);
            assert_eq!(stats.bounced().await?, 1);
            assert_eq!(stats.opened().await?, 2);
            assert_eq!(stats.clicked().await?, 1);
            assert_eq!(stats.delivery_rate().await?, 66.67);
            assert_eq!(stats.bounce_rate().await?, 33.33);
            let daily = stats.daily().await?;
            assert_eq!(daily.len(), 1);
            assert_eq!(
                (daily[0].sent, daily[0].delivered, daily[0].bounced),
                (3, 2, 1)
            );
            Ok::<(), laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn stats_command_prints_the_table() {
    let app = app("stats-command", &[]);
    app.command("mail:stats")
        .await
        .assert_successful()
        .assert_error_output_contains("Mail statistics for the last 7 days:");
    app.scope(async || {
        tracked(MailStatus::Delivered, &[], true, None)
            .await
            .map(drop)
    })
    .await
    .unwrap();
    app.command("mail:stats --days=30")
        .await
        .assert_successful()
        .assert_error_output_contains("Mail statistics for the last 30 days:")
        .assert_output_contains("100%");
}

#[tokio::test]
async fn reports_campaigns_by_tag() {
    let app = app("campaigns", &[("LARAVEL_MAIL_CAMPAIGNS_ENABLED", "true")]);
    app.scope(async || {
        tracked(
            MailStatus::Delivered,
            &["spring"],
            true,
            Some("https://a.test"),
        )
        .await?;
        tracked(
            MailStatus::Delivered,
            &["spring"],
            true,
            Some("https://a.test"),
        )
        .await?;
        tracked(MailStatus::Bounced, &["spring"], false, None).await?;
        tracked(
            MailStatus::Delivered,
            &["spring", "vip"],
            true,
            Some("https://b.test"),
        )
        .await?;
        tracked(MailStatus::Delivered, &[], true, None).await?;

        let report = CampaignReport::default();
        assert_eq!(report.tags().await?, vec!["spring", "vip"]);
        let spring = report.stats("spring").await?;
        assert_eq!(
            (
                spring.sent,
                spring.delivered,
                spring.bounced,
                spring.opened,
                spring.clicked
            ),
            (4, 3, 1, 3, 3)
        );
        assert_eq!(spring.delivery_rate(), 75.0);
        assert_eq!(spring.click_to_open_rate(), 100.0);
        assert_eq!(spring.links[0].0, "https://a.test");
        assert_eq!((spring.links[0].1.clicks, spring.links[0].1.unique), (2, 2));
        assert_eq!(
            spring.to_json()["links"]["https://b.test"]["clicks"],
            json!(1)
        );
        assert_eq!(report.all().await?.len(), 2);

        let unknown = report.stats("nope").await?;
        assert_eq!((unknown.sent, unknown.open_rate()), (0, 0.0));
        Ok::<(), laravel::Error>(())
    })
    .await
    .unwrap();
    app.command("mail:campaign")
        .await
        .assert_successful()
        .assert_output_contains("spring")
        .assert_output_contains("vip");
    app.command("mail:campaign spring")
        .await
        .assert_successful()
        .assert_error_output_contains("Campaign \"spring\"")
        .assert_output_contains("https://a.test");
}

#[tokio::test]
async fn campaign_command_warns_when_disabled() {
    let app = app("campaigns-off", &[]);
    app.command("mail:campaign")
        .await
        .assert_successful()
        .assert_error_output_contains("No tagged emails in this period.");
}

#[test]
fn config_reads_the_env() {
    let env = Env::from_iter([
        (
            "LARAVEL_MAIL_PRUNE_POLICIES".to_owned(),
            "delivered:30, bounced:90".to_owned(),
        ),
        (
            "LARAVEL_MAIL_SUPPRESSION_ENABLED".to_owned(),
            "true".to_owned(),
        ),
        ("LARAVEL_MAIL_PIXEL_ROUTE_PREFIX".to_owned(), "t".to_owned()),
    ]);
    let cfg = MailConfig::from_env(&env);
    assert_eq!(cfg.prune_policies.get("bounced"), Some(&90));
    assert!(cfg.suppression_enabled && cfg.logging_enabled && !cfg.tracking_enabled);
    assert_eq!(cfg.pixel_route_prefix, "t");
    assert_eq!(cfg.tracking_route_prefix, "webhooks/mail");
}

#[test]
fn sns_canonical_message_follows_the_documented_order() {
    let payload = json!({"Type": "Notification", "Message": "m", "MessageId": "1", "Timestamp": "t", "TopicArn": "a", "Subject": "s"});
    assert_eq!(
        canonical_message(&payload).unwrap(),
        "Message\nm\nMessageId\n1\nSubject\ns\nTimestamp\nt\nTopicArn\na\nType\nNotification\n"
    );
    assert_eq!(canonical_message(&json!({"Type": "Other"})), None);
}
