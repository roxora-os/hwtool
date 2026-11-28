//! Translations of the app's own text: gettext, domain `hwtool-gtk`
//! (`/usr/share/locale/<lang>/LC_MESSAGES/hwtool-gtk.mo`, from
//! `po/hwtool-gtk/`). What hwtool prints (plans, errors, notes) comes from
//! hwtool, which translates it itself (domain `hwtool`); pkexec passes the
//! locale variables on to it.
//!
//! `tr!("Switch to the {branch} Kernel?", branch)` translates a message and
//! puts the values in for its `{name}` placeholders, like hwtool's `tr!`.

use std::fmt;

pub const DOMAIN: &str = "hwtool-gtk";
/// hwtool's own domain, for the few of its messages the app recognises.
pub const CLI_DOMAIN: &str = "hwtool";

/// Set the locale from the environment and bind the app's domain. GTK
/// translates its own widgets (and libadwaita its own) from the same locale.
pub fn init() {
    use gettextrs::{
        bind_textdomain_codeset, bindtextdomain, setlocale, textdomain, LocaleCategory,
    };
    let _ = setlocale(LocaleCategory::LcAll, "");
    let dir = locale_dir();
    for d in [DOMAIN, CLI_DOMAIN] {
        let _ = bindtextdomain(d, dir.as_str());
        let _ = bind_textdomain_codeset(d, "UTF-8");
    }
    let _ = textdomain(DOMAIN);
}

/// /usr/share/locale; a test-hooks build (CI) can be pointed at another
/// directory with HWTOOL_LOCALEDIR.
fn locale_dir() -> String {
    #[cfg(feature = "test-hooks")]
    if let Ok(d) = std::env::var("HWTOOL_LOCALEDIR") {
        if !d.is_empty() {
            return d;
        }
    }
    "/usr/share/locale".to_string()
}

pub fn gettext(msgid: &str) -> String {
    if msgid.is_empty() {
        return String::new();
    }
    gettextrs::dgettext(DOMAIN, msgid)
}

/// A message of hwtool's, as hwtool shows it in this locale.
pub fn cli_gettext(msgid: &str) -> String {
    gettextrs::dgettext(CLI_DOMAIN, msgid)
}

/// Put the values in for `{name}`; `{{` and `}}` are braces. An unknown
/// name is left as it is.
pub fn fill(template: &str, args: &[(&str, &dyn fmt::Display)]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if tail.starts_with("{{") || tail.starts_with("}}") {
            out.push_str(&tail[..1]);
            rest = &tail[2..];
            continue;
        }
        if let Some(end) = tail.strip_prefix('{').and_then(|t| t.find('}')) {
            let name = &tail[1..end + 1];
            if let Some((_, v)) = args.iter().find(|(k, _)| *k == name) {
                out.push_str(&v.to_string());
                rest = &tail[end + 2..];
                continue;
            }
        }
        out.push_str(&tail[..1]);
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// A translated message as a `String`: `tr!("Pin {pin}", pin)`,
/// `tr!("{n} %", n = 5)`. The message must be a string literal, which
/// `tools/i18n.py` extracts. main.rs has `#[macro_use] mod i18n;`.
macro_rules! tr {
    ($msg:literal $(,)?) => {
        $crate::i18n::gettext($msg)
    };
    ($msg:literal, $($key:ident $(= $val:expr)?),+ $(,)?) => {
        $crate::i18n::fill(
            &$crate::i18n::gettext($msg),
            &[$((
                ::std::stringify!($key),
                &__tr_arg!($key $(, $val)?) as &dyn ::std::fmt::Display,
            )),+],
        )
    };
}

macro_rules! __tr_arg {
    ($key:ident) => {
        $key
    };
    ($key:ident, $val:expr) => {
        $val
    };
}
