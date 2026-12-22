//! Puts the manager in front of the game in Steam's launch options, and takes it out again.
//! The wrapper goes straight before %command%, so env vars and other wrappers (gamemoderun, mangohud) stay outside it.

pub const LAUNCH_FLAG: &str = "--launch";
const COMMAND: &str = "%command%";

/// Byte range of our wrapper, `"<path>" --launch `, and the path inside it
fn find_wrapper(options: &str) -> Option<(usize, usize, &str)> {
    let at = options.find(COMMAND)?;
    let before = options[..at].strip_suffix(&format!("{} ", LAUNCH_FLAG))?;
    let quoted = before.trim_end().strip_suffix('"')?;
    let open = quoted.rfind('"')?;
    let path = &quoted[open + 1..];
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase().replace(' ', "-");
    file.contains("ron-mod-manager").then_some((open, at, path))
}

/// The manager path our wrapper starts, when the options have one
pub fn wrapper_path(options: &str) -> Option<&str> {
    find_wrapper(options).map(|(_, _, path)| path)
}

/// The options with the manager at `manager` wrapping the game. A wrapper with another path is replaced.
pub fn wrap(options: &str, manager: &str) -> String {
    let rest = unwrap(options);
    let wrapper = format!("\"{}\" {} ", manager, LAUNCH_FLAG);
    match rest.find(COMMAND) {
        Some(at) => format!("{}{}{}", &rest[..at], wrapper, &rest[at..]),
        // Without %command% Steam puts the options after the game, so they move after it
        None if rest.is_empty() => format!("{}{}", wrapper, COMMAND),
        None => format!("{}{} {}", wrapper, COMMAND, rest),
    }
}

/// The options without our wrapper. A bare leading %command% goes too, since Steam treats
/// `%command% -dx12` the same as `-dx12`.
pub fn unwrap(options: &str) -> String {
    let options = options.trim();
    let rest = match find_wrapper(options) {
        Some((start, end, _)) => format!("{}{}", &options[..start], &options[end..]),
        None => options.to_string(),
    };
    match rest.strip_prefix(COMMAND) {
        Some(after) => after.trim().to_string(),
        None => rest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MGR: &str = "/usr/bin/ron-mod-manager";

    fn round_trip(before: &str, after: &str) {
        assert_eq!(wrap(before, MGR), after, "wrapping {:?}", before);
        assert_eq!(unwrap(after), before, "unwrapping {:?}", after);
    }

    #[test]
    fn empty_options() {
        round_trip("", "\"/usr/bin/ron-mod-manager\" --launch %command%");
    }

    #[test]
    fn plain_args_move_after_the_command() {
        round_trip("-dx12 -nosplash", "\"/usr/bin/ron-mod-manager\" --launch %command% -dx12 -nosplash");
    }

    #[test]
    fn other_wrappers_stay_outside() {
        round_trip("gamemoderun %command% -dx12", "gamemoderun \"/usr/bin/ron-mod-manager\" --launch %command% -dx12");
    }

    #[test]
    fn env_vars_stay_in_front() {
        round_trip("PROTON_LOG=1 mangohud %command%", "PROTON_LOG=1 mangohud \"/usr/bin/ron-mod-manager\" --launch %command%");
        round_trip(
            "PROTON_ENABLE_WAYLAND=1 PROTON_USE_NTSYNC=1 PROTON_DLSS_UPGRADE=1 %command%",
            "PROTON_ENABLE_WAYLAND=1 PROTON_USE_NTSYNC=1 PROTON_DLSS_UPGRADE=1 \"/usr/bin/ron-mod-manager\" --launch %command%",
        );
    }

    #[test]
    fn wrapping_twice_adds_one_wrapper() {
        let once = wrap("-dx12", MGR);
        assert_eq!(wrap(&once, MGR), once);
    }

    #[test]
    fn a_moved_manager_gets_the_new_path() {
        let old = wrap("gamemoderun %command%", "/home/a/Old/RoN Mod Manager_0.8.0_amd64.AppImage");
        assert_eq!(wrapper_path(&old), Some("/home/a/Old/RoN Mod Manager_0.8.0_amd64.AppImage"));
        assert_eq!(wrap(&old, MGR), "gamemoderun \"/usr/bin/ron-mod-manager\" --launch %command%");
    }

    #[test]
    fn windows_paths() {
        let exe = r"C:\Program Files\RoN Mod Manager\ron-mod-manager.exe";
        let wrapped = wrap("-dx12", exe);
        assert_eq!(wrapped, r#""C:\Program Files\RoN Mod Manager\ron-mod-manager.exe" --launch %command% -dx12"#);
        assert_eq!(wrapper_path(&wrapped), Some(exe));
        assert_eq!(unwrap(&wrapped), "-dx12");
    }

    #[test]
    fn another_tools_launch_flag_is_not_ours() {
        let other = "\"/opt/other-tool\" --launch %command%";
        assert_eq!(wrapper_path(other), None);
        assert_eq!(unwrap(other), other);
    }

    #[test]
    fn no_wrapper_reads_as_none() {
        assert_eq!(wrapper_path("-dx12"), None);
        assert_eq!(wrapper_path("gamemoderun %command%"), None);
    }
}
