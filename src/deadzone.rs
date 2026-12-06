//! Stick dead zones, applied to every input report before the game sees it.
//!
//! Inner: movements closer to the centre than this are ignored (stick drift).
//! Outer: full tilt is reached this far before the stick's edge.
//! Both are radial, so diagonals stay smooth, and the range in between is
//! stretched so output still runs from 0 to full.
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};

/// Highest value either slider allows, in percent of stick travel.
pub const MAX: u8 = 50;

/// [left inner, left outer, right inner, right outer], in percent.
static ZONES: [AtomicU8; 4] = [
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
    AtomicU8::new(0),
];
/// Latest raw stick position (lx, ly, rx, ry), for the live preview.
static RAW: AtomicU32 = AtomicU32::new(0x8080_8080);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Zone {
    pub inner: u8,
    pub outer: u8,
}

pub fn configure(left: Zone, right: Zone) {
    for (slot, v) in ZONES
        .iter()
        .zip([left.inner, left.outer, right.inner, right.outer])
    {
        slot.store(v.min(MAX), Ordering::Relaxed);
    }
}

pub fn zones() -> [Zone; 2] {
    let z = |i: usize| ZONES[i].load(Ordering::Relaxed);
    [
        Zone {
            inner: z(0),
            outer: z(1),
        },
        Zone {
            inner: z(2),
            outer: z(3),
        },
    ]
}

/// The latest raw stick positions: [(lx, ly), (rx, ry)].
pub fn raw() -> [(u8, u8); 2] {
    let v = RAW.load(Ordering::Relaxed).to_le_bytes();
    [(v[0], v[1]), (v[2], v[3])]
}

/// Applies both sticks' dead zones to a USB input report (bytes 1–4).
pub fn apply(usb: &mut [u8; 64]) {
    RAW.store(
        u32::from_le_bytes([usb[1], usb[2], usb[3], usb[4]]),
        Ordering::Relaxed,
    );
    let [left, right] = zones();
    (usb[1], usb[2]) = shape(usb[1], usb[2], left);
    (usb[3], usb[4]) = shape(usb[3], usb[4], right);
}

/// One stick through its dead zone. Unchanged when both are 0.
pub fn shape(x: u8, y: u8, zone: Zone) -> (u8, u8) {
    if zone.inner == 0 && zone.outer == 0 {
        return (x, y);
    }
    let (dx, dy) = ((x as f32 - 128.) / 127., (y as f32 - 128.) / 127.);
    let length = (dx * dx + dy * dy).sqrt();
    let inner = zone.inner.min(MAX) as f32 / 100.;
    let edge = 1. - zone.outer.min(MAX) as f32 / 100.;
    if length <= inner || length == 0. {
        return (128, 128);
    }
    let scaled = ((length - inner) / (edge - inner)).min(1.);
    let to = |d: f32| (128. + (d / length * scaled).clamp(-1., 1.) * 127.).round() as u8;
    // Full tilt reaches the end of the range on the stick's own axis.
    let to = |d: f32| match to(d) {
        255 => 255,
        1 if d < 0. => 0,
        v => v,
    };
    (to(dx), to(dy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_zones_change_nothing() {
        for (x, y) in [(0, 0), (128, 128), (255, 37), (130, 126)] {
            assert_eq!(shape(x, y, Zone::default()), (x, y));
        }
    }

    #[test]
    fn inner_zone_ignores_small_movements_and_keeps_full_range() {
        let zone = Zone {
            inner: 10,
            outer: 0,
        };
        assert_eq!(shape(140, 128, zone), (128, 128)); // ~9 % off centre
        assert_eq!(shape(128, 115, zone), (128, 128));
        let (x, y) = shape(160, 128, zone); // ~25 %: just past the zone
        assert!(x > 128 && x < 160 && y == 128, "{x}");
        assert_eq!(shape(255, 128, zone), (255, 128));
        assert_eq!(shape(128, 0, zone), (128, 0));
    }

    #[test]
    fn outer_zone_reaches_full_tilt_early() {
        let zone = Zone {
            inner: 0,
            outer: 20,
        };
        assert_eq!(shape(230, 128, zone), (255, 128)); // ~80 % → full
        let (x, _) = shape(192, 128, zone); // ~50 % → ~63 %
        assert!((205..=210).contains(&x), "{x}");
    }

    #[test]
    fn diagonals_stay_on_their_angle() {
        let zone = Zone {
            inner: 10,
            outer: 10,
        };
        let (x, y) = shape(200, 200, zone);
        assert_eq!(x, y);
        let (x, y) = shape(56, 200, zone);
        assert_eq!(x as i32 - 128, -(y as i32 - 128));
    }

    #[test]
    fn reports_are_changed_in_place_and_raw_is_kept() {
        configure(
            Zone {
                inner: 20,
                outer: 0,
            },
            Zone::default(),
        );
        let mut usb = [0u8; 64];
        usb[1..5].copy_from_slice(&[150, 128, 150, 128]);
        apply(&mut usb);
        assert_eq!(&usb[1..5], &[128, 128, 150, 128]);
        assert_eq!(raw(), [(150, 128), (150, 128)]);
        configure(Zone::default(), Zone::default());
    }
}
