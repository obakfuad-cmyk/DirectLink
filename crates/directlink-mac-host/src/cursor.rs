//! Which of the usual pointer shapes is on screen.

use std::ptr::null_mut;
use std::sync::OnceLock;

use objc2::rc::{autoreleasepool, Retained};
use objc2::{msg_send, ClassType};
use objc2_app_kit::{NSCursor, NSImage};
use objc2_core_graphics::{CGDataProvider, CGImage};

/// What tells two pointers apart: the size and hot spot, and the picture itself.
type Look = ([i64; 4], u64);

fn look(cursor: &NSCursor) -> Look {
    let image: Retained<NSImage> = cursor.image();
    let (size, spot) = (image.size(), cursor.hotSpot());
    // SAFETY: The optional arguments may be null. The image is only read.
    let picture = unsafe { image.CGImageForProposedRect_context_hints(null_mut(), None, None) };
    let bytes = CGDataProvider::data(CGImage::data_provider(picture.as_deref()).as_deref());
    // FNV-1a. The pictures are small.
    let hash = bytes.map_or(0, |d| {
        d.to_vec().iter().fold(0xCBF2_9CE4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01B3))
    });
    ([size.width, size.height, spot.x, spot.y].map(|v| (v * 16.0) as i64), hash)
}

/// The looks of the shapes that viewers know, with their numbers on the wire.
fn known() -> &'static [(Look, u8)] {
    static KNOWN: OnceLock<Vec<(Look, u8)>> = OnceLock::new();
    KNOWN.get_or_init(|| {
        // Each is missing until the program has an application object, whatever the bindings say.
        macro_rules! cursor {
            ($name:ident) => {{
                // SAFETY: A class method without arguments that returns a cursor or nil.
                let c: Option<Retained<NSCursor>> = unsafe { msg_send![NSCursor::class(), $name] };
                c
            }};
        }
        let shapes = [
            (cursor!(arrowCursor), 0),
            (cursor!(IBeamCursor), 1),
            (cursor!(crosshairCursor), 3),
            (cursor!(resizeLeftRightCursor), 7),
            (cursor!(resizeLeftCursor), 7),
            (cursor!(resizeRightCursor), 7),
            (cursor!(resizeUpDownCursor), 8),
            (cursor!(resizeUpCursor), 8),
            (cursor!(resizeDownCursor), 8),
            (cursor!(openHandCursor), 9),
            (cursor!(closedHandCursor), 9),
            (cursor!(operationNotAllowedCursor), 10),
            (cursor!(pointingHandCursor), 11),
        ];
        shapes.iter().filter_map(|(c, n)| Some((look(c.as_ref()?), *n))).collect()
    })
}

/// Number of the pointer's shape, and whether it is visible. Others count as an arrow.
pub fn cursor_shape() -> Option<(u8, bool)> {
    autoreleasepool(|_| {
        #[allow(deprecated)]
        let now = look(&*NSCursor::currentSystemCursor()?);
        Some((known().iter().find(|(l, _)| *l == now).map_or(0, |(_, n)| *n), true))
    })
}
