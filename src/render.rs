//! Rendering stored templates: `{{ $var }}` / `{!! $var !!}` placeholders, the layout, CSS
//! inlining, the [`TemplateMail`] mailable and the template preview.

use std::sync::LazyLock;

use laravel::mail::{Mailable, Message};
use regex::{Captures, Regex};
use serde_json::{Map, Value};

use crate::config;
use crate::models::MailTemplate;

/// The rendered subject, HTML and text of a template.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    pub subject: String,
    pub html: String,
    pub text: Option<String>,
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\{!!\s*\$?([A-Za-z_][A-Za-z0-9_.]*)\s*!!\}|\{\{\s*\$?([A-Za-z_][A-Za-z0-9_.]*)\s*\}\}",
    )
    .expect("valid regex")
});

/// Replace `{{ $name }}` (HTML-escaped) and `{!! $name !!}` (raw) with values from `data`; the
/// `$` is optional and `a.b` reads nested objects. A missing variable renders `""`.
///
/// ponytail: only Blade's echo tags; `@if`/`@foreach` directives stay as text. A template
/// language (minijinja) is the upgrade if templates need logic.
#[must_use]
pub fn render_string(template: &str, data: &Map<String, Value>) -> String {
    PLACEHOLDER
        .replace_all(template, |caps: &Captures<'_>| {
            let (raw, name) = match (caps.get(1), caps.get(2)) {
                (Some(name), _) => (true, name.as_str()),
                (_, Some(name)) => (false, name.as_str()),
                _ => unreachable!(),
            };
            let mut parts = name.split('.');
            let first = parts.next().and_then(|key| data.get(key));
            let value = parts.fold(first, |value, key| value.and_then(|v| v.get(key)));
            let text = match value {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
            };
            if raw { text } else { escape(&text) }
        })
        .into_owned()
}

/// `htmlspecialchars(ENT_QUOTES)`.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#039;"),
            c => out.push(c),
        }
    }
    out
}

/// Inline `<style>` rules into `style` attributes (PHP `CssToInlineStyles`).
///
/// # Errors
///
/// When the CSS can't be parsed.
pub fn inline_css(html: &str) -> laravel::Result<String> {
    css_inline::CssInliner::options()
        // never fetch <link> stylesheets: template HTML may point anywhere
        .link_tags(css_inline::TagHandling::Keep)
        .build()
        .inline(html)
        .map_err(|e| laravel::Error::msg(format!("couldn't inline the CSS: {e}")))
}

/// The HTML body: rendered, wrapped in the template's layout (or `templates_default_layout`) as
/// `slot`, CSS inlined when `templates_inline_css` is on.
fn html(
    template: &MailTemplate,
    data: &Map<String, Value>,
    locale: Option<&str>,
) -> laravel::Result<String> {
    let cfg = config();
    let mut html = render_string(&template.html_body_for(locale), data);
    if let Some(layout) = template
        .layout
        .clone()
        .or(cfg.templates_default_layout)
        .filter(|l| !l.is_empty())
    {
        let mut with_slot = data.clone();
        with_slot.insert("slot".into(), Value::String(html));
        html = render_string(&layout, &with_slot);
    }
    if cfg.templates_inline_css {
        html = inline_css(&html)?;
    }
    Ok(html)
}

pub(crate) fn preview(
    template: &MailTemplate,
    data: &Map<String, Value>,
    locale: Option<&str>,
) -> laravel::Result<Preview> {
    let mut merged = template.example_data();
    merged.extend(data.clone());
    let text = template.text_body_for(locale);
    Ok(Preview {
        subject: render_string(&template.subject_for(locale), &merged),
        html: html(template, &merged, locale)?,
        text: (!text.is_empty()).then(|| render_string(&text, &merged)),
    })
}

/// A mailable built from a stored template (PHP `TemplateMailable` / `TemplateNotificationMailable`).
///
/// Load it with [`TemplateMail::load`] (the active template with the key) or
/// [`TemplateMail::new`] + [`use_template`](Self::use_template); send it with
/// [`crate::to`] (logged and tracked) or `laravel::mail::to` (plain). Without a template the
/// subject is `""` and the body empty, like the PHP fallback.
#[derive(Clone, Debug)]
pub struct TemplateMail {
    key: String,
    data: Map<String, Value>,
    locale: Option<String>,
    recipient: Option<String>,
    template: Option<MailTemplate>,
}

impl TemplateMail {
    /// A mail for the template `key`, without loading it.
    #[must_use]
    pub fn new(key: impl Into<String>, data: Map<String, Value>) -> Self {
        Self {
            key: key.into(),
            data,
            locale: None,
            recipient: None,
            template: None,
        }
    }

    /// A mail for the active template `key` (none when `templates_enabled` is off or no template
    /// matches).
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn load(key: impl Into<String>, data: Map<String, Value>) -> laravel::Result<Self> {
        let mut mail = Self::new(key, data);
        if config().templates_enabled {
            mail.template = MailTemplate::find_active(&mail.key).await?;
        }
        Ok(mail)
    }

    /// Use this template instead of looking it up.
    #[must_use]
    pub fn use_template(mut self, template: MailTemplate) -> Self {
        self.template = Some(template);
        self
    }

    /// Render in this locale instead of `APP_LOCALE`.
    #[must_use]
    pub fn locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    /// Send to this address (also used for the `{email}` of the unsubscribe URL).
    #[must_use]
    pub fn to(mut self, email: impl Into<String>) -> Self {
        self.recipient = Some(email.into());
        self
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub const fn data(&self) -> &Map<String, Value> {
        &self.data
    }

    /// The resolved template.
    #[must_use]
    pub const fn template(&self) -> Option<&MailTemplate> {
        self.template.as_ref()
    }
}

impl Mailable for TemplateMail {
    fn build(&self) -> laravel::Result<Message> {
        let mut message = Message::new();
        if let Some(email) = &self.recipient {
            message = message.to(email.as_str());
        }
        let Some(template) = &self.template else {
            return Ok(message.subject(""));
        };
        let locale = self.locale.as_deref();
        message = message
            .subject(render_string(&template.subject_for(locale), &self.data))
            .html(html(template, &self.data, locale)?)
            .header("X-LaravelMail-TemplateID", template.id.to_string());
        let text = template.text_body_for(locale);
        if !text.is_empty() {
            message = message.text(render_string(&text, &self.data));
        }
        for (name, value) in unsubscribe_headers(self.recipient.as_deref().unwrap_or_default()) {
            message = message.header(name, value);
        }
        Ok(message)
    }
}

/// `List-Unsubscribe` (+ `List-Unsubscribe-Post` for a URL) when `unsubscribe_enabled`.
#[must_use]
pub fn unsubscribe_headers(recipient: &str) -> Vec<(&'static str, String)> {
    let cfg = config();
    if !cfg.unsubscribe_enabled {
        return Vec::new();
    }
    let mut values = Vec::new();
    let url = cfg.unsubscribe_url.filter(|u| !u.is_empty());
    if let Some(url) = &url {
        let email: String = url::form_urlencoded::byte_serialize(recipient.as_bytes()).collect();
        values.push(format!("<{}>", url.replace("{email}", &email)));
    }
    if let Some(mailto) = cfg.unsubscribe_mailto.filter(|m| !m.is_empty()) {
        values.push(format!("<mailto:{mailto}?subject=unsubscribe>"));
    }
    if values.is_empty() {
        return Vec::new();
    }
    let mut headers = vec![("List-Unsubscribe", values.join(", "))];
    if url.is_some() {
        headers.push((
            "List-Unsubscribe-Post",
            "List-Unsubscribe=One-Click".to_owned(),
        ));
    }
    headers
}
