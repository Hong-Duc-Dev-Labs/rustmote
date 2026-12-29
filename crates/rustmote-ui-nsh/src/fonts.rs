//! Vercel Geist font assets (SIL Open Font License 1.1, see `assets/fonts/OFL.txt`).
//!
//! Only the six static weights the UI uses are embedded: Geist Sans
//! Regular/Medium/SemiBold/Bold and Geist Mono Regular/SemiBold. `nsh`'s
//! DirectWrite text engine registers them through the app `Root::font`, and
//! [`tokens`] points the default `font-sans` / `font-mono` tokens at them so
//! UI text falls back to Geist Sans while explicit `font_family` mono styles
//! resolve Geist Mono.

use nsh_core::element::{FONT_MONO, FONT_SANS, Tokens};

/// UI text family (Geist Sans).
pub const SANS: &str = "Geist";
/// Telemetry / code family (Geist Mono).
pub const MONO: &str = "Geist Mono";

pub static SANS_REGULAR: &[u8] = include_bytes!("../assets/fonts/Geist-Regular.ttf");
pub static SANS_MEDIUM: &[u8] = include_bytes!("../assets/fonts/Geist-Medium.ttf");
pub static SANS_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Geist-SemiBold.ttf");
pub static SANS_BOLD: &[u8] = include_bytes!("../assets/fonts/Geist-Bold.ttf");
pub static MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/GeistMono-Regular.ttf");
pub static MONO_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/GeistMono-SemiBold.ttf");

/// Every embedded font file, in registration order.
pub const FONT_FILES: [&[u8]; 6] = [
    SANS_REGULAR,
    SANS_MEDIUM,
    SANS_SEMIBOLD,
    SANS_BOLD,
    MONO_REGULAR,
    MONO_SEMIBOLD,
];

/// nsh design tokens with the shadcn defaults and Geist as the UI/mono font.
#[must_use]
pub fn tokens() -> Tokens {
    let mut tokens = nsh_base::tokens_of(None).unwrap_or_default();
    tokens.set_font(FONT_SANS, SANS);
    tokens.set_font(FONT_MONO, MONO);
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_fonts_parse_with_expected_families() {
        let expected = [
            (SANS_REGULAR, SANS),
            (SANS_MEDIUM, SANS),
            (SANS_SEMIBOLD, SANS),
            (SANS_BOLD, SANS),
            (MONO_REGULAR, MONO),
            (MONO_SEMIBOLD, MONO),
        ];
        for (data, family) in expected {
            assert_eq!(
                nsh_core::font_family(data).as_deref(),
                Ok(family),
                "embedded font family mismatch"
            );
        }
        assert_eq!(FONT_FILES.len(), expected.len());
    }

    #[test]
    fn tokens_point_default_and_mono_fonts_at_geist() {
        let tokens = tokens();
        assert_eq!(tokens.font(FONT_SANS).map(|f| &**f), Some(SANS));
        assert_eq!(tokens.font(FONT_MONO).map(|f| &**f), Some(MONO));
    }
}
