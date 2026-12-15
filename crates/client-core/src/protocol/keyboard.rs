//! Physical INPUT keys use HID usages. Scan codes belong to the local backend.

pub const KEYBOARD: u32 = 0x07 << 16;
pub const CONSUMER: u32 = 0x0C << 16;

pub fn physical(usage: u32) -> bool {
    matches!(usage & 0xffff_0000, KEYBOARD | CONSUMER) && usage & 0xffff != 0
}

/// Caps Lock, Num Lock and Scroll Lock, in `LockState` field order.
pub const LOCKS: [u32; 3] = [KEYBOARD | 0x39, KEYBOARD | 0x53, KEYBOARD | 0x47];

pub fn lock_index(usage: u32) -> Option<usize> {
    LOCKS.iter().position(|lock| *lock == usage)
}

/// Shift, Ctrl, Alt and GUI keys on either side.
pub fn modifier(usage: u32) -> bool {
    (KEYBOARD | 0xe0..=KEYBOARD | 0xe7).contains(&usage)
}

/// A modifier stays pressed until all ordinary keys have been released.
pub fn releases(keys: &std::collections::BTreeSet<u32>) -> impl Iterator<Item = u32> + '_ {
    keys.iter()
        .copied()
        .filter(|key| !modifier(*key))
        .chain(keys.iter().copied().filter(|key| modifier(*key)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_consumer_keys_before_modifiers() {
        let control = KEYBOARD | 0xe0;
        let media = CONSUMER | 0xcd;
        assert!(physical(media));
        assert!(!physical(0x41));
        let keys = [control, media].into_iter().collect();
        assert_eq!(releases(&keys).collect::<Vec<_>>(), [media, control]);
    }
}
