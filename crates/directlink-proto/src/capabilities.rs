use serde::{Deserialize, Serialize};

use crate::error::ProtoError;

/// Host-owned per-peer capability bitmask (`u32`).
///
/// Enforced both cryptographically (in Guest Invite Tokens) and at Host dispatch
/// before executing any remote action.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[repr(transparent)]
pub struct Capabilities(pub u32);

impl Capabilities {
    pub const NONE: Self = Self(0);

    pub const VIEW_SCREEN: Self = Self(1 << 0);
    pub const AUDIO_LISTEN: Self = Self(1 << 1);
    pub const AUDIO_MIC_IN: Self = Self(1 << 2);
    pub const KEYBOARD_SCANCODE: Self = Self(1 << 3);
    pub const KEYBOARD_UNICODE: Self = Self(1 << 4);
    pub const MOUSE: Self = Self(1 << 5);
    pub const GAMEPAD: Self = Self(1 << 6);
    pub const STYLUS: Self = Self(1 << 7);
    pub const CLIPBOARD_READ: Self = Self(1 << 8);
    pub const CLIPBOARD_WRITE: Self = Self(1 << 9);
    pub const FILE_SEND_TO_HOST: Self = Self(1 << 10);
    pub const FILE_RECEIVE_FROM_HOST: Self = Self(1 << 11);
    pub const FULL_FS_ACCESS: Self = Self(1 << 12);
    pub const VIRTUAL_DISPLAY: Self = Self(1 << 13);
    pub const UNATTENDED_ADMIN: Self = Self(1 << 14);

    /// View-only observer preset.
    pub const VIEW_ONLY: Self = Self(Self::VIEW_SCREEN.0 | Self::AUDIO_LISTEN.0);

    /// Co-op party guest default: screen, host audio, and isolated gamepad slot.
    pub const GUEST_COOP_DEFAULT: Self =
        Self(Self::VIEW_SCREEN.0 | Self::AUDIO_LISTEN.0 | Self::GAMEPAD.0);

    /// Full trusted device preset (all 15 capabilities enabled).
    pub const TRUSTED_FULL: Self = Self((1 << 15) - 1);

    /// Bitmask of all currently defined capability flags.
    pub const ALL_KNOWN: Self = Self::TRUSTED_FULL;

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL_KNOWN.0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Enforce that `self` grants every bit in `required`.
    #[inline]
    pub const fn require(self, required: Self) -> Result<(), ProtoError> {
        if self.contains(required) {
            Ok(())
        } else {
            Err(ProtoError::MissingCapability {
                required,
                granted: self,
            })
        }
    }
}

impl std::ops::BitOr for Capabilities {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl std::ops::BitOrAssign for Capabilities {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.insert(rhs);
    }
}

impl std::ops::BitAnd for Capabilities {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        self.intersect(rhs)
    }
}

impl std::ops::BitAndAssign for Capabilities {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}
