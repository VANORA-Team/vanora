//! Local endpoint names and access rights shared by the Windows helper and runtime.

/// SYNCHRONIZE, READ_CONTROL, FILE_READ_ATTRIBUTES, FILE_WRITE_DATA, and FILE_READ_DATA.
/// FILE_APPEND_DATA would also allow the client to create pipe instances.
pub const WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS: u32 = 0x0012_0083;

/// Build the local Windows pipe path from an administrator-assigned name.
pub fn windows_desktop_pipe_path(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some(format!(r"\\.\pipe\Vanora.ComputerUse-v1.{name}"))
}

/// Check the numeric SID syntax before using it in a Windows security descriptor.
pub fn valid_windows_desktop_sid(sid: &str) -> bool {
    let Some(sid) = sid.strip_prefix("S-1-") else {
        return false;
    };
    let mut parts = sid.split('-');
    let authority = parts.next().unwrap_or_default();
    let value = if let Some(hex) = authority
        .strip_prefix("0x")
        .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        u64::from_str_radix(hex, 16).ok()
    } else if authority.bytes().all(|byte| byte.is_ascii_digit()) {
        authority.parse::<u64>().ok()
    } else {
        None
    };
    value.is_some_and(|value| value <= 0xffff_ffff_ffff)
        && parts.enumerate().all(|(index, part)| {
            index < 15
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && part.parse::<u32>().is_ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_names_cannot_supply_a_path_or_remote_host() {
        assert_eq!(
            windows_desktop_pipe_path("test-desktop_1").as_deref(),
            Some(r"\\.\pipe\Vanora.ComputerUse-v1.test-desktop_1")
        );
        for name in [
            "",
            ".",
            r"\\host\pipe\remote",
            r"another\pipe",
            "test desktop",
            "图形",
        ] {
            assert!(windows_desktop_pipe_path(name).is_none(), "{name:?}");
        }
        assert!(windows_desktop_pipe_path(&"a".repeat(65)).is_none());
    }

    #[test]
    fn only_numeric_sids_can_enter_the_windows_security_descriptor() {
        for sid in ["S-1-5-18", "S-1-5-80-0-1-2-3-4", "S-1-0xabcdef012345-7"] {
            assert!(valid_windows_desktop_sid(sid), "{sid}");
        }
        for sid in [
            "SY",
            "S-2-5-18",
            "S-1-5-",
            "S-1-0x+1-7",
            "S-1-0x00000000000001g-7",
            "S-1-281474976710656-7",
            "S-1-5-4294967296",
            "S-1-5-18)(A;;GA;;;WD",
            "S-1-5-+18",
            "S-1-5-18\0",
        ] {
            assert!(!valid_windows_desktop_sid(sid), "{sid:?}");
        }
        assert!(!valid_windows_desktop_sid(&format!(
            "S-1-5{}",
            "-1".repeat(16)
        )));
        assert_eq!(WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS & 0x4, 0);
    }
}
