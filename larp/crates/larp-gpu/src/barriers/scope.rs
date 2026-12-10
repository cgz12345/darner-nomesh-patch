pub(crate) const SYNC_NONE: u32 = 0;
pub(crate) const SYNC_ALL: u32 = 1;
pub(crate) const ACCESS_COMMON: u32 = 0;
pub(crate) const ACCESS_NO_ACCESS: u32 = 0x8000_0000;
pub(crate) const LAYOUT_UNDEFINED: u32 = u32::MAX;

pub(crate) const fn texture_scope(layout: u32, access: u32, sync: u32) -> (u32, u32) {
    if access == ACCESS_NO_ACCESS && layout != LAYOUT_UNDEFINED {
        (ACCESS_COMMON, SYNC_ALL)
    } else if sync == SYNC_NONE || sync & SYNC_ALL != 0 {
        (access, SYNC_ALL)
    } else {
        (access, sync)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defined_no_access_uses_legal_full_scope() {
        for layout in 0..=30 {
            for sync in [SYNC_NONE, SYNC_ALL, 0x200] {
                assert_eq!(texture_scope(layout, ACCESS_NO_ACCESS, sync), (ACCESS_COMMON, SYNC_ALL));
            }
        }
    }

    #[test]
    fn undefined_keeps_no_access_and_orders_aliases() {
        assert_eq!(texture_scope(LAYOUT_UNDEFINED, ACCESS_NO_ACCESS, SYNC_NONE), (ACCESS_NO_ACCESS, SYNC_ALL));
        assert_eq!(texture_scope(LAYOUT_UNDEFINED, ACCESS_NO_ACCESS, 0x200), (ACCESS_NO_ACCESS, 0x200));
    }

    #[test]
    fn valid_specific_scopes_stay_specific() {
        assert_eq!(texture_scope(8, 0x400, 0x200), (0x400, 0x200));
        assert_eq!(texture_scope(6, 0x80, 0x10), (0x80, 0x10));
        assert_eq!(texture_scope(8, 0x400, SYNC_NONE), (0x400, SYNC_ALL));
        assert_eq!(texture_scope(8, 0x400, SYNC_ALL | 0x200), (0x400, SYNC_ALL));
    }
}
