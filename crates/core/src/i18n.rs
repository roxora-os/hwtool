//! Translations. hwtool's messages are in English in the source and are
//! looked up with gettext in the `hwtool` domain
//! (`/usr/share/locale/<lang>/LC_MESSAGES/hwtool.mo`), so they follow the
//! locale (LANGUAGE, LC_ALL, LC_MESSAGES, LANG) and stay English without a
//! translation. The `.po` files are in `po/hwtool/`; `tools/i18n.py`
//! extracts the messages and checks the translations.
//!
//! A message is written with [`t!`](crate::t) (or [`tr!`](crate::tr) for a
//! plain `String`). Placeholders are names in braces, given after the
//! message, as in `t!("cannot read {path}", path)` or
//! `t!("step {n} failed", n = i + 1)`; `{name:#}` formats the value with
//! `{:#}` (an error with its causes).
//!
//! A [`Text`] keeps the English message next to the translated one. It
//! shows the translation, except inside [`english`]: the log file in
//! /var/log/hwtool and the plan's fingerprint are written in English, so a
//! log reads the same for everyone and a plan confirmed in one language is
//! the same plan in another.

use std::cell::Cell;
use std::fmt;
use std::ops::Deref;

/// The gettext domain of hwtool's messages.
pub const DOMAIN: &str = "hwtool";

/// Where the `.mo` files are installed.
pub const LOCALE_DIR: &str = "/usr/share/locale";

thread_local! {
    static ENGLISH: Cell<bool> = const { Cell::new(false) };
}

/// Set the locale from the environment and bind the `hwtool` domain. Called
/// once at the start of the program.
pub fn init() {
    use gettextrs::{
        bind_textdomain_codeset, bindtextdomain, setlocale, textdomain, LocaleCategory,
    };
    // Without a usable locale (one that is not installed) glibc stays in the
    // C locale and every message is English.
    let _ = setlocale(LocaleCategory::LcAll, "");
    let _ = bindtextdomain(DOMAIN, locale_dir());
    let _ = bind_textdomain_codeset(DOMAIN, "UTF-8");
    let _ = textdomain(DOMAIN);
}

/// The directory with the `.mo` files. A debug build (the tests) can be
/// pointed at another one with HWTOOL_LOCALEDIR; a release build always
/// uses /usr/share/locale.
fn locale_dir() -> String {
    #[cfg(debug_assertions)]
    if let Ok(d) = std::env::var("HWTOOL_LOCALEDIR") {
        if !d.is_empty() {
            return d;
        }
    }
    LOCALE_DIR.to_string()
}

/// Run `f` with every [`Text`] shown in English.
pub fn english<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENGLISH.with(|e| e.set(self.0));
        }
    }
    let _restore = Restore(ENGLISH.with(|e| e.replace(true)));
    f()
}

/// True inside [`english`].
pub fn in_english() -> bool {
    ENGLISH.with(|e| e.get())
}

/// The translation of `msgid`, or `msgid` itself.
pub fn gettext(msgid: &str) -> String {
    if msgid.is_empty() {
        return String::new();
    }
    gettextrs::dgettext(DOMAIN, msgid)
}

/// Something that formats as a string only when it is shown, so that
/// inside [`english`] the [`Text`]s in it come out in English.
pub struct Lazy<F: Fn() -> String>(pub F);

impl<F: Fn() -> String> fmt::Display for Lazy<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&(self.0)())
    }
}

/// A message in English and in the language of the locale.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text {
    en: String,
    shown: String,
}

impl Text {
    /// Text that is not translated (a name, a path, a program's output).
    pub fn plain(s: impl Into<String>) -> Text {
        let s = s.into();
        Text {
            en: s.clone(),
            shown: s,
        }
    }

    /// Translate `msgid` and put `args` in for its placeholders. Use the
    /// [`t!`](crate::t) macro, which the message extractor finds.
    pub fn translate(msgid: &str, args: &[(&str, &dyn fmt::Display)]) -> Text {
        let en = english(|| fill(msgid, args));
        let shown = if in_english() {
            en.clone()
        } else {
            fill(&gettext(msgid), args)
        };
        Text { en, shown }
    }

    /// A message given with [`nt!`](crate::nt), translated now. It has no
    /// placeholders.
    pub fn later(msgid: &str) -> Text {
        Text::translate(msgid, &[])
    }

    /// The English text.
    pub fn en(&self) -> &str {
        &self.en
    }

    /// The text in the locale's language.
    pub fn as_str(&self) -> &str {
        &self.shown
    }

    pub fn into_string(self) -> String {
        self.shown
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if in_english() { &self.en } else { &self.shown })
    }
}

impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        &self.shown
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Text {
        Text::plain(s)
    }
}

impl From<String> for Text {
    fn from(s: String) -> Text {
        Text::plain(s)
    }
}

impl From<&String> for Text {
    fn from(s: &String) -> Text {
        Text::plain(s.clone())
    }
}

impl From<Text> for String {
    fn from(t: Text) -> String {
        t.shown
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.shown == other
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.shown == *other
    }
}

impl PartialEq<String> for Text {
    fn eq(&self, other: &String) -> bool {
        &self.shown == other
    }
}

impl serde::Serialize for Text {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// Put the values in for `{name}` and `{name:#}`; `{{` and `}}` are braces.
/// An unknown name is left as it is.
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
        if tail.starts_with('{') {
            if let Some(end) = tail.find('}') {
                let inner = &tail[1..end];
                let (name, alt) = match inner.strip_suffix(":#") {
                    Some(n) => (n, true),
                    None => (inner, false),
                };
                if let Some((_, v)) = args.iter().find(|(k, _)| *k == name) {
                    if alt {
                        out.push_str(&format!("{v:#}"));
                    } else {
                        out.push_str(&v.to_string());
                    }
                    rest = &tail[end + 1..];
                    continue;
                }
            }
        }
        out.push_str(&tail[..1]);
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// A translated message as a [`Text`]:
/// `t!("cannot read {path}", path)`, `t!("{n} of {of}", n = i + 1, of)`.
/// The first argument must be a string literal, which `tools/i18n.py`
/// extracts.
#[macro_export]
macro_rules! t {
    ($msg:literal $(,)?) => {
        $crate::i18n::Text::translate($msg, &[])
    };
    ($msg:literal, $($key:ident $(= $val:expr)?),+ $(,)?) => {
        $crate::i18n::Text::translate(
            $msg,
            &[$((
                ::std::stringify!($key),
                &$crate::__t_arg!($key $(, $val)?) as &dyn ::std::fmt::Display,
            )),+],
        )
    };
}

/// A message to translate later, where it is shown: a `const` or a table
/// entry. It is the string literal itself; show it with
/// [`Text::later`]. `tools/i18n.py` extracts it like [`t!`](crate::t).
#[macro_export]
macro_rules! nt {
    ($msg:literal) => {
        $msg
    };
}

/// A translated message as a `String`, with the same arguments as
/// [`t!`](crate::t).
#[macro_export]
macro_rules! tr {
    ($($arg:tt)*) => {
        $crate::t!($($arg)*).into_string()
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __t_arg {
    ($key:ident) => {
        $key
    };
    ($key:ident, $val:expr) => {
        $val
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_filled() {
        let path = "/boot/armbianEnv.txt";
        // The macro, with a message the extractor does not see.
        macro_rules! check {
            ($m:literal) => {
                crate::t!($m, path, n = 1 + 1, of = 3)
            };
        }
        let t = check!("cannot read {path} ({n} of {of})");
        assert_eq!(t, "cannot read /boot/armbianEnv.txt (2 of 3)");
        assert_eq!(fill("{{x}} {y} {z}", &[("y", &1)]), "{x} 1 {z}");
    }

    #[test]
    fn english_inside_english() {
        let t = Text {
            en: "Back up".into(),
            shown: "备份".into(),
        };
        assert_eq!(t.to_string(), "备份");
        assert_eq!(english(|| t.to_string()), "Back up");
        let outer = Text::translate("step {t}", &[("t", &t)]);
        assert_eq!(outer.en(), "step Back up");
        assert_eq!(outer.as_str(), "step 备份");
        let e = anyhow::anyhow!(t.clone()).context(Text::plain("Failed"));
        assert_eq!(english(|| format!("{e:#}")), "Failed: Back up");
        assert_eq!(format!("{e:#}"), "Failed: 备份");
    }
}
