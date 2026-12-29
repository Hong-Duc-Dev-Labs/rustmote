use serde::{Deserialize, Serialize};

/// Host capability bitflags advertised in `ControlMsg::Hello`.
///
/// Unknown bits are ignored by receivers for forward compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostCapabilities(u8);

impl HostCapabilities {
    pub const SCREEN_HOST: Self = Self(1 << 0);
    pub const INPUT_HOST: Self = Self(1 << 1);
    pub const VIRTUAL_DISPLAY: Self = Self(1 << 2);
    pub const UNICODE_IME: Self = Self(1 << 3);
    pub const RAW_SCANCODE: Self = Self(1 << 4);
    pub const AUDIO_SYSTEM: Self = Self(1 << 5);
    pub const AUDIO_MIC: Self = Self(1 << 6);
    pub const FILE_TRANSFER: Self = Self(1 << 7);
    pub const KNOWN_BITS: u8 = 0xFF;
    /// Only the primary connection negotiates session-wide media and files.
    pub const PRIMARY: Self = Self::AUDIO_SYSTEM.union(Self::AUDIO_MIC).union(Self::FILE_TRANSFER);

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub const fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn unknown_bits(self) -> u8 {
        self.0 & !Self::KNOWN_BITS
    }
}
