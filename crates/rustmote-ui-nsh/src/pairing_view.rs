//! Pairing UI helpers: crisp QR rendering (`qrcode` → SVG), 6-digit PIN
//! validation, 120 s pairing-window countdowns and 4-digit SAS formatting.
//!
//! The actual SPAKE2/QR handshakes live in `rustmote-transport::pairing`; this
//! module only prepares/validates what the Windows UI shows and accepts.

use std::time::{Duration, Instant};

use qrcode::QrCode;
use rustmote_transport::pairing::{PAIRING_WINDOW, QR_TICKET_TTL};
use rustmote_transport::{PairingWindowInfo, SasCode};

/// Quiet-zone modules around the QR symbol.
pub const QR_QUIET_ZONE: usize = 4;

/// Square QR module matrix (`true` = dark module).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    size: usize,
    modules: Vec<bool>,
}

impl QrMatrix {
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    #[must_use]
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }

    /// Dark-module count (useful for tests and layout sanity).
    #[must_use]
    pub fn dark_count(&self) -> usize {
        self.modules.iter().filter(|dark| **dark).count()
    }
}

/// Encode `text` as a QR module matrix (medium error correction).
pub fn generate_qr(text: &str) -> Result<QrMatrix, String> {
    let code = QrCode::new(text.as_bytes()).map_err(|err| format!("QR encode failed: {err}"))?;
    let size = code.width();
    let modules = code
        .to_colors()
        .into_iter()
        .map(|color| color == qrcode::types::Color::Dark)
        .collect::<Vec<_>>();
    if modules.len() != size * size {
        return Err("QR module matrix has an unexpected size".to_string());
    }
    Ok(QrMatrix { size, modules })
}

/// Render the matrix as a self-contained SVG (quiet zone included) for the
/// `nsh` `svg(ImageSrc::svg_markup(..))` element so it stays crisp at any DPI.
pub fn render_qr_svg(matrix: &QrMatrix) -> String {
    let side = matrix.size + QR_QUIET_ZONE * 2;
    let mut path = String::with_capacity(matrix.dark_count() * 12);
    for y in 0..matrix.size {
        for x in 0..matrix.size {
            if matrix.is_dark(x, y) {
                use std::fmt::Write as _;
                let _ = write!(path, "M{} {}h1v1h-1z", x + QR_QUIET_ZONE, y + QR_QUIET_ZONE);
            }
        }
    }
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {side} {side}" shape-rendering="crispEdges"><rect width="{side}" height="{side}" fill="#ffffff"/><path d="{path}" fill="#000000"/></svg>"##
    )
}

/// Encode a pairing payload string into a QR SVG, or return a placeholder-free
/// error string for the UI.
pub fn qr_svg(text: &str) -> Result<String, String> {
    generate_qr(text).map(|matrix| render_qr_svg(&matrix))
}

/// Validate the 6-digit SPAKE2 PIN typed by a viewer.
pub fn validate_pin(pin: &str) -> Result<(), &'static str> {
    if pin.len() != 6 || !pin.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("PIN must be exactly 6 digits");
    }
    Ok(())
}

/// Human-readable 4-digit SAS code shown on both peers before approval.
#[must_use]
pub fn format_sas(sas: SasCode) -> String {
    format!("{:04}", sas.0)
}

/// Mode label for the pairing UI badge.
#[must_use]
pub fn pair_mode_label(mode: rustmote_transport::PairModeKind) -> &'static str {
    match mode {
        rustmote_transport::PairModeKind::Qr => "QR ticket",
        rustmote_transport::PairModeKind::Pin => "6-digit PIN",
    }
}

/// Timing of an open host pairing window (120 s) and its single-use QR ticket
/// (60 s), counted from the moment the window was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingCountdown {
    opened_at: Instant,
}

impl PairingCountdown {
    #[must_use]
    pub fn start(now: Instant) -> Self {
        Self { opened_at: now }
    }

    #[must_use]
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.opened_at)
    }

    /// Seconds left in the 120 s pairing window (0 once expired).
    #[must_use]
    pub fn window_remaining_secs(&self, now: Instant) -> u64 {
        PAIRING_WINDOW.saturating_sub(self.elapsed(now)).as_secs()
    }

    /// Seconds left on the 60 s single-use QR ticket (0 once expired).
    #[must_use]
    pub fn qr_remaining_secs(&self, now: Instant) -> u64 {
        QR_TICKET_TTL.saturating_sub(self.elapsed(now)).as_secs()
    }

    #[must_use]
    pub fn window_expired(&self, now: Instant) -> bool {
        self.elapsed(now) >= PAIRING_WINDOW
    }

    #[must_use]
    pub fn qr_expired(&self, now: Instant) -> bool {
        self.elapsed(now) >= QR_TICKET_TTL
    }
}

/// What the host pairing card renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPairingCard {
    pub qr_svg: String,
    pub pin: String,
    pub qr_expired: bool,
    pub window_expired: bool,
    pub window_remaining_secs: u64,
    pub qr_remaining_secs: u64,
}

/// Build the host pairing card from the transport's current window info.
pub fn host_pairing_card(
    info: &PairingWindowInfo,
    countdown: PairingCountdown,
    now: Instant,
) -> Result<HostPairingCard, String> {
    Ok(HostPairingCard {
        qr_svg: qr_svg(&info.qr_text)?,
        pin: info.pin.clone(),
        qr_expired: countdown.qr_expired(now),
        window_expired: countdown.window_expired(now),
        window_remaining_secs: countdown.window_remaining_secs(now),
        qr_remaining_secs: countdown.qr_remaining_secs(now),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"version":1,"endpoint_id":"ae58ff8833241ac82d6ff7611046ed67b917d5b2f259a8c8e9a4d1a1c7a9e3f1","relay_url":"https://use1-1.relay.iroh.network/","lan_addrs":["192.168.1.10:53412"],"pairing_nonce":"0123456789abcdef0123456789abcdef","expires_at":1799999999}"#;

    #[test]
    fn qr_matrix_is_square_and_contains_finder_patterns() {
        let matrix = generate_qr(SAMPLE).expect("QR");
        assert!(matrix.size() >= 21 && matrix.size() % 4 == 1);
        assert!(matrix.dark_count() > matrix.size());
        // Finder pattern corners: 7x7 dark border with a 3x3 dark center.
        for (ox, oy) in [(0, 0), (matrix.size() - 7, 0), (0, matrix.size() - 7)] {
            for i in 0..7 {
                assert!(
                    matrix.is_dark(ox + i, oy),
                    "top border of finder at {ox},{oy}"
                );
                assert!(
                    matrix.is_dark(ox, oy + i),
                    "left border of finder at {ox},{oy}"
                );
            }
            assert!(
                matrix.is_dark(ox + 3, oy + 3),
                "center of finder at {ox},{oy}"
            );
            assert!(!matrix.is_dark(ox + 1, oy + 1), "quiet ring of finder");
        }
    }

    #[test]
    fn qr_svg_is_self_contained_and_escapes_no_text() {
        let svg = qr_svg(SAMPLE).expect("svg");
        let matrix = generate_qr(SAMPLE).unwrap();
        let side = matrix.size() + QR_QUIET_ZONE * 2;
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.contains(&format!("viewBox=\"0 0 {side} {side}\"")));
        assert!(svg.contains("<rect width=\""));
        assert!(svg.contains("<path d=\"M"));
        assert!(svg.ends_with("</svg>"));
        // The payload text itself is never embedded in the SVG.
        assert!(!svg.contains("endpoint_id"));
    }

    #[test]
    fn different_payloads_produce_different_symbols() {
        let a = generate_qr("rustmote:a").unwrap();
        let b = generate_qr("rustmote:b").unwrap();
        assert_ne!(a, b);
        assert!(matches!(generate_qr(&"x".repeat(5000)), Err(_)));
    }

    #[test]
    fn pin_validation_accepts_only_six_digits() {
        assert!(validate_pin("123456").is_ok());
        assert!(validate_pin("000000").is_ok());
        assert!(validate_pin("12345").is_err());
        assert!(validate_pin("1234567").is_err());
        assert!(validate_pin("12a456").is_err());
        assert!(validate_pin("").is_err());
        assert!(validate_pin("１２３４５６").is_err());
    }

    #[test]
    fn sas_is_always_four_digits() {
        assert_eq!(format_sas(SasCode(0)), "0000");
        assert_eq!(format_sas(SasCode(42)), "0042");
        assert_eq!(format_sas(SasCode(9876)), "9876");
    }

    #[test]
    fn countdown_tracks_window_and_qr_ticket_expiry() {
        let started = Instant::now();
        let countdown = PairingCountdown::start(started);
        assert_eq!(countdown.window_remaining_secs(started), 120);
        assert_eq!(countdown.qr_remaining_secs(started), 60);
        let t30 = started + Duration::from_secs(30);
        assert_eq!(countdown.window_remaining_secs(t30), 90);
        assert_eq!(countdown.qr_remaining_secs(t30), 30);
        assert!(!countdown.qr_expired(t30));
        let t60 = started + Duration::from_secs(60);
        assert!(countdown.qr_expired(t60));
        assert!(!countdown.window_expired(t60));
        assert_eq!(countdown.window_remaining_secs(t60), 60);
        let t120 = started + Duration::from_secs(120);
        assert!(countdown.window_expired(t120));
        assert_eq!(countdown.window_remaining_secs(t120), 0);
    }

    #[test]
    fn host_card_exposes_svg_pin_and_expiry() {
        let now = Instant::now();
        let payload = rustmote_transport::QrPairingPayload {
            version: 1,
            endpoint_id: iroh::SecretKey::generate().public().to_string(),
            relay_url: None,
            lan_addrs: vec!["192.168.1.10:53412".to_string()],
            pairing_nonce: "0123456789abcdef0123456789abcdef".to_string(),
            expires_at: 4_000_000_000,
        };
        let info = PairingWindowInfo {
            qr_text: payload.encode().unwrap(),
            payload,
            pin: "654321".to_string(),
        };
        let card = host_pairing_card(
            &info,
            PairingCountdown::start(now),
            now + Duration::from_secs(61),
        )
        .unwrap();
        assert_eq!(card.pin, "654321");
        assert!(card.qr_expired);
        assert!(!card.window_expired);
        assert_eq!(card.window_remaining_secs, 59);
        assert!(card.qr_svg.contains("<svg"));
    }
}
