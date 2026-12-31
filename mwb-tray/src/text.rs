//! Texts in Turkish and English.

use std::sync::OnceLock;

fn turkish() -> bool {
    static TURKISH: OnceLock<bool> = OnceLock::new();
    *TURKISH.get_or_init(|| match std::env::var("BETTER_MWB_LANG") {
        Ok(lang) => lang.starts_with("tr"),
        #[cfg(windows)]
        Err(_) => crate::system::prefers_turkish(),
        #[cfg(not(windows))]
        Err(_) => false,
    })
}

/// The text in the language of the user.
pub fn t(tr: &'static str, en: &'static str) -> &'static str {
    if turkish() {
        tr
    } else {
        en
    }
}

/// Like [`t`], with every `{}` replaced by the next argument.
pub fn tf(tr: &'static str, en: &'static str, args: &[&str]) -> String {
    let mut parts = t(tr, en).split("{}");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for (i, part) in parts.enumerate() {
        out += args.get(i).copied().unwrap_or_default();
        out += part;
    }
    out
}

pub fn size(bytes: u64) -> String {
    let (value, unit) = match bytes {
        0..1_000 => return format!("{bytes} B"),
        1_000..1_000_000 => (bytes as f64 / 1e3, "KB"),
        1_000_000..1_000_000_000 => (bytes as f64 / 1e6, "MB"),
        _ => (bytes as f64 / 1e9, "GB"),
    };
    let text = if value < 10.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    };
    format!("{} {unit}", if turkish() { text.replace('.', ",") } else { text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_inserted() {
        assert_eq!(tf("{} ve {}.", "{} ve {}.", &["a", "{}"]), "a ve {}.");
        assert_eq!(tf("yok", "yok", &["a"]), "yok");
    }
}
