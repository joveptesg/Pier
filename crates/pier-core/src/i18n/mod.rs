//! Internationalization (i18n) for the admin panel.
//!
//! The translation catalog is embedded at compile time by the
//! `rust_i18n::i18n!("locales", fallback = "en")` invocation in the crate root
//! (`main.rs`). English is the source locale and the fallback for any missing
//! key or unknown locale.
//!
//! Request flow:
//!   1. [`locale_layer`] runs as the outermost middleware. It resolves the best
//!      locale for the request and binds it to the [`CURRENT_LOCALE`] task-local
//!      for the lifetime of the downstream handler.
//!   2. Templates call the MiniJinja `t()` function (registered in
//!      `ui::templates::init_templates`), which delegates to [`translate`] and
//!      reads the locale back from the task-local.
//!
//! A `tokio::task_local!` is used deliberately — not a `thread_local!` nor
//! `rust_i18n::set_locale()`. The locale must follow the request across `.await`
//! points (ruling out thread-locals, which a task can migrate off of) and must
//! never leak between concurrent requests sharing a worker thread (ruling out
//! the process-global locale that `set_locale` mutates).

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

tokio::task_local! {
    /// The resolved locale for the in-flight request. Bound by [`locale_layer`]
    /// for the duration of the downstream handler; read by [`current_locale`].
    pub static CURRENT_LOCALE: String;
}

/// The locale active for the current request, or `"en"` when called outside a
/// request scope (startup, background tasks, unit tests).
pub fn current_locale() -> String {
    CURRENT_LOCALE
        .try_with(|loc| loc.clone())
        .unwrap_or_else(|_| "en".to_string())
}

/// Pick the best locale for a request, constrained to the locales compiled into
/// the catalog. Priority:
///   1. the `pier_locale` cookie set by the UI language switcher (per-browser);
///   2. the browser's `Accept-Language` header;
///   3. the source locale `"en"`.
fn resolve_locale(req: &Request) -> String {
    // `available_locales!()` may yield `Vec<String>` or `Vec<&str>` depending on
    // the rust-i18n version; normalise to owned strings, then borrow as the
    // `&[&str]` that `accept_language::intersection` expects.
    let owned: Vec<String> = rust_i18n::available_locales!()
        .iter()
        .map(|loc| loc.to_string())
        .collect();
    let supported: Vec<&str> = owned.iter().map(|loc| loc.as_str()).collect();

    // 1. Explicit choice persisted by the switcher. Validated against the
    //    compiled-in locales so a stale/garbage cookie can't pin a missing one.
    if let Some(choice) = cookie_value(req, "pier_locale") {
        if supported.contains(&choice) {
            return choice.to_string();
        }
    }

    // 2. Browser preference.
    let header = req
        .headers()
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");

    accept_language::intersection(header, &supported)
        .first()
        .map(|loc| loc.to_string())
        .unwrap_or_else(|| "en".to_string())
}

/// Read one cookie value out of the request's `Cookie` header without pulling in
/// a cookie-jar dependency. Matches the whole `name` segment so `pier_locale`
/// never collides with e.g. `pier_locale_x` or the session cookie. Over HTTP/2
/// browsers send each cookie as its own `Cookie` header, so every one is read.
fn cookie_value<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|header| header.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))
}

/// Axum middleware: resolve the request locale and bind it to [`CURRENT_LOCALE`]
/// for everything downstream — auth middleware, page handlers, and response
/// rendering (including localized error responses, once those land).
///
/// Installed as the outermost layer in `main.rs` so the binding is already live
/// before any inner middleware or handler runs.
pub async fn locale_layer(req: Request, next: Next) -> Response {
    let locale = resolve_locale(&req);
    CURRENT_LOCALE.scope(locale, next.run(req)).await
}

/// Translate an error-message key for the current request locale.
///
/// Used at `AppError` construction sites so error responses are localizable:
/// `AppError::BadRequest(te("errors.username_required"))`. Resolution happens
/// inside the request task, so [`current_locale`] is the caller's locale.
pub fn te(key: &str) -> String {
    let locale = current_locale();
    rust_i18n::t!(key, locale = &locale).to_string()
}

/// Like [`te`] but substitutes `%{name}` placeholders from `args`, for error
/// messages that interpolate runtime values:
/// `te_args("errors.project_not_found", &[("id", &id)])`.
pub fn te_args(key: &str, args: &[(&str, &str)]) -> String {
    let locale = current_locale();
    let mut rendered = rust_i18n::t!(key, locale = &locale).to_string();
    for (name, value) in args {
        rendered = rendered.replace(&format!("%{{{name}}}"), value);
    }
    rendered
}

/// Escape text for a single-quoted JS string inside an HTML attribute or
/// `<script>`: quotes, backslash, markup characters and line breaks become
/// `\uXXXX`, so a translation can never end the string or the attribute.
fn js_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\'' | '"' | '`' | '\\' | '<' | '>' | '&' | '\n' | '\r' | '\u{2028}' | '\u{2029}' => {
                escaped.push_str(&format!("\\u{:04x}", ch as u32))
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Raw state and category values the panel shows as badges (`running`,
/// `completed`, `database`, …); each has a label in the `state_labels` section.
const STATE_LABELS: &[&str] = &[
    "running",
    "stopped",
    "exited",
    "created",
    "restarting",
    "paused",
    "dead",
    "removing",
    "deploying",
    "building",
    "pending",
    "queued",
    "provisioning",
    "failed",
    "error",
    "success",
    "completed",
    "cancelled",
    "timeout",
    "partial",
    "skipped",
    "online",
    "offline",
    "unreachable",
    "unknown",
    "active",
    "application",
    "database",
    "git",
    "service",
];

/// Backing implementation of the MiniJinja `state_labels_js()` function: a JS
/// object literal mapping every raw state value to its label in the current
/// language, for the `stateLabel()` helper in `base.html`.
pub fn state_labels_js() -> minijinja::Value {
    let locale = current_locale();
    let body: Vec<String> = STATE_LABELS
        .iter()
        .map(|key| {
            let label = crate::_rust_i18n_try_translate(&locale, format!("state_labels.{key}"))
                .map(|label| label.to_string())
                .unwrap_or_else(|| key.to_string());
            format!("{key}:'{}'", js_escape(&label))
        })
        .collect();
    minijinja::Value::from_safe_string(format!("{{{}}}", body.join(",")))
}

/// The localized word for a status value stored in the database (`success`,
/// `pending`, …) from the `status_words` catalog section, for messages that
/// quote a status; the raw value when the catalog has no word for it.
pub fn status_word(status: &str) -> String {
    let locale = current_locale();
    crate::_rust_i18n_try_translate(&locale, format!("status_words.{status}"))
        .map(|word| word.to_string())
        .unwrap_or_else(|| status.to_string())
}

/// Backing implementation of the MiniJinja `t()` function.
///
/// - `{{ t("key") }}` looks `key` up in the catalog for the current request
///   locale.
/// - `{{ t("key", name=value) }}` additionally substitutes `%{name}`
///   placeholders from the keyword arguments.
///
/// Interpolation is done here (not via `t!`'s own `name = value` form) because
/// the placeholder names are only known at template-render time, not at compile
/// time. We therefore fetch the raw translated string with its `%{...}`
/// placeholders intact and replace them ourselves.
pub fn translate(key: &str, kwargs: minijinja::value::Kwargs) -> Result<String, minijinja::Error> {
    let locale = current_locale();
    let mut rendered = rust_i18n::t!(key, locale = &locale).to_string();

    for name in kwargs.args() {
        let value: minijinja::Value = kwargs.get(name)?;
        rendered = rendered.replace(&format!("%{{{name}}}"), &value.to_string());
    }
    // Surfaces caller typos: a kwarg that matched no placeholder is an error.
    kwargs.assert_all_used()?;

    Ok(rendered)
}

/// CLDR plural categories, in the order the catalog suffixes are tried.
const PLURAL_CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

/// The CLDR plural category of `n` in `locale`, for the integer counts the
/// panel shows. Covers the locales Pier ships; anything else uses the English
/// rule. Must agree with the browser's `Intl.PluralRules`, which picks the form
/// for counts rendered client-side (see `pl()` in `base.html`).
pub fn plural_category(locale: &str, n: i64) -> &'static str {
    let n = n.unsigned_abs();
    match locale.split('-').next().unwrap_or(locale) {
        "ru" | "uk" => {
            let (m10, m100) = (n % 10, n % 100);
            if m10 == 1 && m100 != 11 {
                "one"
            } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
                "few"
            } else {
                "many"
            }
        }
        "fr" | "pt" => {
            if n <= 1 {
                "one"
            } else {
                "other"
            }
        }
        "ja" | "zh" | "ko" => "other",
        _ => {
            if n == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

/// The plural forms of `base` (catalog keys `<base>_one`, `<base>_few`, …,
/// `<base>_other`) for `locale`, with the locale they came from. A locale that
/// doesn't define `<base>_other` falls back to English as a whole, so forms of
/// two languages are never mixed.
fn plural_forms(locale: &str, base: &str) -> (String, Vec<(&'static str, String)>) {
    let backend = crate::_rust_i18n_backend();
    for loc in [locale, "en"] {
        let forms: Vec<(&'static str, String)> = PLURAL_CATEGORIES
            .iter()
            .filter_map(|cat| {
                backend
                    .translate(loc, &format!("{base}_{cat}"))
                    .map(|text| (*cat, text.to_string()))
            })
            .collect();
        if forms.iter().any(|(cat, _)| *cat == "other") {
            return (loc.to_string(), forms);
        }
    }
    ("en".to_string(), vec![("other", base.to_string())])
}

/// The form of `base` for `count` in `locale`, with `%{count}` filled in.
pub fn plural_text(locale: &str, base: &str, count: i64) -> String {
    let (loc, forms) = plural_forms(locale, base);
    let cat = plural_category(&loc, count);
    let text = forms
        .iter()
        .find(|(c, _)| *c == cat)
        .or_else(|| forms.iter().find(|(c, _)| *c == "other"))
        .map(|(_, text)| text.as_str())
        .unwrap_or(base);
    text.replace("%{count}", &count.to_string())
}

/// Backing implementation of the MiniJinja `tn()` function: the plural form of
/// `base` for `count` (a number the server knows at render time), with
/// `%{count}` and any other `%{name}` placeholders filled in.
/// `{{ tn('packages_detail.versions', package.version_count) }}`.
/// A missing count renders as 0 rather than failing the whole page.
pub fn translate_plural(
    base: &str,
    count: Option<i64>,
    kwargs: minijinja::value::Kwargs,
) -> Result<String, minijinja::Error> {
    let mut rendered = plural_text(&current_locale(), base, count.unwrap_or(0));
    for name in kwargs.args() {
        let value: minijinja::Value = kwargs.get(name)?;
        rendered = rendered.replace(&format!("%{{{name}}}"), &value.to_string());
    }
    kwargs.assert_all_used()?;
    Ok(rendered)
}

/// Backing implementation of the MiniJinja `pf()` function: the plural forms of
/// `base` for the current locale as a JavaScript object literal
/// (`{one:'…',few:'…',other:'…'}`), for counts computed in the browser:
/// `x-text="pl(items.length, {{ pf('canvas.services_n') }})"`.
///
/// Every character that could end a JS string or an HTML attribute (`'`, `"`,
/// `` ` ``, `\`, `<`, `>`, `&`, line breaks) is written as a `\uXXXX` escape, so
/// the literal is valid both inside a `<script>` block and inside a
/// double-quoted attribute; it is therefore marked safe (no HTML escaping).
pub fn plural_forms_js(base: &str) -> minijinja::Value {
    let (_, forms) = plural_forms(&current_locale(), base);
    let body: Vec<String> = forms
        .iter()
        .map(|(cat, text)| format!("{cat}:'{}'", js_escape(text)))
        .collect();
    minijinja::Value::from_safe_string(format!("{{{}}}", body.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- rust-i18n runtime-API guarantees the bridge depends on (the Step-1
    // spike, kept as regression coverage). ---

    /// `t!` accepts a runtime `&str` key and a runtime locale expression.
    #[test]
    fn t_accepts_runtime_key_and_locale() {
        let key = String::from("test_fixtures.plain");
        let loc = String::from("en");
        let got = rust_i18n::t!(key.as_str(), locale = loc.as_str());
        assert_eq!(got, "Spike works");
    }

    /// With no interpolation vars passed, `t!` leaves `%{...}` intact so we can
    /// substitute ourselves.
    #[test]
    fn t_leaves_placeholders_untouched_when_no_vars() {
        let raw = rust_i18n::t!("test_fixtures.interp", locale = "en");
        assert!(
            raw.contains("%{name}"),
            "expected raw placeholder, got: {raw}"
        );
    }

    /// Unknown locales fall back to the source locale.
    #[test]
    fn t_falls_back_to_source_locale() {
        let got = rust_i18n::t!("test_fixtures.plain", locale = "zz-XX");
        assert_eq!(got, "Spike works");
    }

    /// A real catalog key resolves to its English source string.
    #[test]
    fn real_key_resolves() {
        assert_eq!(rust_i18n::t!("nav.dashboard", locale = "en"), "Dashboard");
    }

    // --- Bridge + negotiation behaviour. ---

    /// Outside a request scope, the current locale defaults to `en`.
    #[test]
    fn current_locale_defaults_to_en_outside_request() {
        assert_eq!(current_locale(), "en");
    }

    /// The MiniJinja `t()` function resolves a key and interpolates kwargs.
    #[test]
    fn minijinja_t_resolves_and_interpolates() {
        let mut env = minijinja::Environment::new();
        env.add_function("t", translate);

        let plain = env
            .render_str("{{ t('test_fixtures.plain') }}", minijinja::context! {})
            .unwrap();
        assert_eq!(plain, "Spike works");

        let interp = env
            .render_str(
                "{{ t('test_fixtures.interp', name='World') }}",
                minijinja::context! {},
            )
            .unwrap();
        assert_eq!(interp, "Hello, World");
    }

    /// `te` resolves an error key, and `te_args` substitutes `%{name}`.
    #[test]
    fn te_resolves_and_interpolates() {
        assert_eq!(te("errors.unauthorized"), "Unauthorized");
        assert_eq!(
            te_args("errors.name_conflict", &[("name", "web")]),
            "Resource 'web' already exists"
        );
    }

    /// An `Accept-Language` naming only uncompiled locales resolves to `en`, and a
    /// missing/garbage header also resolves to `en`.
    #[test]
    fn resolve_locale_constrained_to_available() {
        let with_header = Request::builder()
            .header(axum::http::header::ACCEPT_LANGUAGE, "ko,tr;q=0.8,en;q=0.5")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(resolve_locale(&with_header), "en");

        let no_header = Request::builder().body(axum::body::Body::empty()).unwrap();
        assert_eq!(resolve_locale(&no_header), "en");
    }

    /// Every non-English catalog resolves to real translations distinct from the
    /// English source for prose keys.
    #[test]
    fn translations_resolve() {
        let locales: Vec<String> = rust_i18n::available_locales!()
            .iter()
            .map(|loc| loc.to_string())
            .filter(|loc| loc != "en")
            .collect();
        assert!(locales.iter().any(|loc| loc == "es"));
        assert!(locales.iter().any(|loc| loc == "zh-CN"));
        for locale in &locales {
            for key in ["login.username", "dashboard.subtitle", "common.cancel"] {
                let en = rust_i18n::t!(key, locale = "en");
                let tr = rust_i18n::t!(key, locale = locale);
                assert_ne!(en, tr, "{locale} should differ from en for {key}");
            }
        }
    }

    /// The `pier_locale` cookie (set by the switcher) wins over `Accept-Language`;
    /// an unknown cookie value is ignored and negotiation falls through.
    #[test]
    fn resolve_locale_cookie_precedence() {
        let chosen = Request::builder()
            .header(axum::http::header::COOKIE, "foo=bar; pier_locale=es; baz=1")
            .header(axum::http::header::ACCEPT_LANGUAGE, "zh-CN")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(resolve_locale(&chosen), "es");

        let unknown = Request::builder()
            .header(axum::http::header::COOKIE, "pier_locale=ko")
            .header(axum::http::header::ACCEPT_LANGUAGE, "zh-CN")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(resolve_locale(&unknown), "zh-CN");

        // HTTP/2 splits cookies into separate headers; the locale may not be first.
        let split = Request::builder()
            .header(axum::http::header::COOKIE, "__Host-pier_session=abc")
            .header(axum::http::header::COOKIE, "pier_locale=fr")
            .header(axum::http::header::ACCEPT_LANGUAGE, "ru")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(resolve_locale(&split), "fr");
    }

    /// The plural rules match CLDR (and so the browser's `Intl.PluralRules`).
    #[test]
    fn plural_categories_follow_cldr() {
        for (locale, n, cat) in [
            ("en", 0, "other"),
            ("en", 1, "one"),
            ("en", 2, "other"),
            ("es", 1, "one"),
            ("ru", 1, "one"),
            ("ru", 21, "one"),
            ("ru", 11, "many"),
            ("ru", 2, "few"),
            ("ru", 22, "few"),
            ("ru", 12, "many"),
            ("ru", 5, "many"),
            ("ru", 0, "many"),
            ("fr", 0, "one"),
            ("fr", 2, "other"),
            ("pt-BR", 1, "one"),
            ("pt-BR", 2, "other"),
            ("ja", 1, "other"),
            ("zh-CN", 1, "other"),
        ] {
            assert_eq!(plural_category(locale, n), cat, "{locale} {n}");
        }
    }

    /// `plural_text` picks the locale's form, and falls back to English as a
    /// whole for a locale without the forms.
    #[test]
    fn plural_text_picks_locale_forms() {
        let base = "servers_detail.containers_n";
        assert_eq!(plural_text("en", base, 1), "1 container");
        assert_eq!(plural_text("en", base, 3), "3 containers");
        assert_eq!(plural_text("ru", base, 21), "21 контейнер");
        assert_eq!(plural_text("ru", base, 3), "3 контейнера");
        assert_eq!(plural_text("ru", base, 5), "5 контейнеров");
        assert_eq!(plural_text("ja", base, 3), "3個のコンテナ");
        assert_eq!(plural_text("ko", base, 1), "1 container");
    }

    /// `pf()` output is a JS object literal with every quote, angle bracket and
    /// ampersand escaped, so it is safe in `<script>` and in attributes.
    #[test]
    fn plural_forms_js_escapes_markup() {
        let js = plural_forms_js("test_fixtures.quoted").to_string();
        assert!(js.starts_with("{one:'") && js.ends_with("'}"), "{js}");
        let inner = &js[6..js.len() - 2];
        for bad in ['"', '<', '>', '&', '\n'] {
            assert!(!inner.contains(bad), "unescaped {bad:?} in {js}");
        }
        assert!(js.contains("\\u0027"), "{js}");
        assert!(js.contains("other:'\\u003cb\\u003e%{count}"), "{js}");
    }

    /// Every badge value has a label in every catalog, and the JS map carries
    /// the label of the current language.
    #[test]
    fn state_labels_cover_every_locale() {
        for loc in rust_i18n::available_locales!() {
            for key in STATE_LABELS {
                assert!(
                    crate::_rust_i18n_backend()
                        .translate(&loc, &format!("state_labels.{key}"))
                        .is_some(),
                    "{loc} lacks state_labels.{key}"
                );
            }
        }
        assert!(state_labels_js().to_string().contains("running:'running'"));
        let ru = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(
                CURRENT_LOCALE.scope("ru".to_string(), async { state_labels_js().to_string() }),
            );
        assert!(ru.contains("database:'база данных'"), "{ru}");
    }
}
