//! Linux evdev key codes (what Wayland's wl_keyboard reports) to QEMU "qnum" codes: XT set-1
//! scancodes, with 0x80 added for E0-prefixed keys. QEMU turns these into USB HID usages for the
//! guest, so the macOS keyboard layout decides what a key types, as on a real Mac.

pub fn qnum(evdev: u32) -> Option<u32> {
    Some(match evdev {
        // KEY_ESC (1) .. KEY_KPDOT (83) are numerically identical to their XT scancodes.
        1..=83 => evdev,
        86 => 0x56,  // KEY_102ND (ISO key left of Z)
        87 => 0x57,  // F11
        88 => 0x58,  // F12
        96 => 0x9c,  // KP Enter
        97 => 0x9d,  // Right Ctrl
        98 => 0xb5,  // KP /
        99 => 0xb7,  // SysRq / Print
        100 => 0xb8, // Right Alt (macOS: right Option)
        102 => 0xc7, // Home
        103 => 0xc8, // Up
        104 => 0xc9, // Page Up
        105 => 0xcb, // Left
        106 => 0xcd, // Right
        107 => 0xcf, // End
        108 => 0xd0, // Down
        109 => 0xd1, // Page Down
        110 => 0xd2, // Insert (macOS: Help)
        111 => 0xd3, // Delete (forward delete)
        113 => 0xa0, // Mute
        114 => 0xae, // Volume Down
        115 => 0xb0, // Volume Up
        117 => 0x59, // KP =
        119 => 0xc6, // Pause
        125 => 0xdb, // Left Super (macOS: Command)
        126 => 0xdc, // Right Super (macOS: Command)
        127 => 0xdd, // Menu / Compose
        183 => 0x64, // F13
        _ => return None,
    })
}

pub const LEFT_META: u32 = 0xdb;

/// Ctrl <-> Command (Super), both sides.
pub fn swap_ctrl_cmd(q: u32) -> u32 {
    match q { 0x1d => 0xdb, 0xdb => 0x1d, 0x9d => 0xdc, 0xdc => 0x9d, x => x }
}
pub const KEY_W: u32 = 0x11;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_keys() {
        assert_eq!(qnum(1), Some(0x01));   // Esc
        assert_eq!(qnum(30), Some(0x1e));  // A
        assert_eq!(qnum(103), Some(0xc8)); // Up
        assert_eq!(qnum(125), Some(0xdb)); // Super -> Cmd
        assert_eq!(qnum(183), Some(0x64)); // F13
        assert_eq!(qnum(190), None);
        assert_eq!(qnum(500), None);
    }
}
