//! "Report a problem": the address of the form on GitHub, and what Zipp fills in on it. That's
//! Zipp's version and the system's, and nothing else: no names, paths, files or logs. The app
//! opens the address in the browser, and the person reads it over and presses Submit there.

/// The form, `.github/ISSUE_TEMPLATE/problem.yml`. Its `version` and `system` boxes are filled in
/// by the parts of the address with those names.
const FORM: &str = "https://github.com/Beroris/zipp/issues/new?template=problem.yml";

/// The form's address, with the two versions filled in.
pub fn form_url(version: &str, system: &str) -> String {
    format!("{FORM}&version={}&system={}", encoded(version), encoded(system))
}

/// What will be filled in, said before anything is opened.
pub fn hint(version: &str, system: &str) -> String {
    format!("Fills in only Zipp {version} and {system}. Nothing is posted until you press Submit.")
}

/// Windows by its build number, such as "Windows 11 (build 26200)": 11 still calls itself 10
/// everywhere but in that number.
pub fn windows_name(build: Option<u32>) -> String {
    match build {
        Some(build) => format!("Windows {} (build {build})", if build >= 22000 { "11" } else { "10" }),
        None => "Windows".into(),
    }
}

/// Linux by the name in `/etc/os-release`, such as "Ubuntu 24.04.1 LTS".
pub fn linux_name(os_release: &str) -> String {
    let name = os_release.lines().find_map(|line| line.trim().strip_prefix("PRETTY_NAME="));
    let name = name.map(|name| name.trim_matches(['"', '\''])).filter(|name| !name.is_empty());
    name.unwrap_or("Linux").chars().take(60).collect()
}

/// macOS by the version in `SystemVersion.plist`, such as "macOS 15.4".
pub fn mac_name(plist: &str) -> String {
    let version = plist.split_once("<key>ProductVersion</key>").and_then(|(_, rest)| rest.split_once("<string>")).and_then(|(_, rest)| rest.split_once("</string>"));
    version.map_or("macOS".into(), |(version, _)| format!("macOS {}", version.trim()))
}

/// Text as it goes in an address: letters, digits and "-._~" as they are, the rest as %XX.
fn encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_has_the_two_versions_and_nothing_else() {
        assert_eq!(
            form_url("1.1.0", "Windows 11 (build 26200)"),
            "https://github.com/Beroris/zipp/issues/new?template=problem.yml&version=1.1.0&system=Windows%2011%20%28build%2026200%29"
        );
    }

    #[test]
    fn what_goes_in_cannot_add_to_the_address() {
        let url = form_url("1&title=x#y", "a=b c\u{e9}\"");
        assert_eq!(url, format!("{FORM}&version=1%26title%3Dx%23y&system=a%3Db%20c%C3%A9%22"));
    }

    #[test]
    fn the_form_has_the_boxes_the_address_fills_in() {
        let form = include_str!("../../../.github/ISSUE_TEMPLATE/problem.yml");
        for id in ["version", "system"] {
            assert!(form.lines().any(|line| line.trim() == format!("id: {id}")), "no {id} box");
        }
    }

    #[test]
    fn it_says_what_is_filled_in_before_opening_anything() {
        assert_eq!(hint("1.1.0", "Windows 11 (build 26200)"), "Fills in only Zipp 1.1.0 and Windows 11 (build 26200). Nothing is posted until you press Submit.");
    }

    #[test]
    fn the_system_is_named_by_its_version_alone() {
        assert_eq!(windows_name(Some(26200)), "Windows 11 (build 26200)");
        assert_eq!(windows_name(Some(19045)), "Windows 10 (build 19045)");
        assert_eq!(windows_name(None), "Windows");
        assert_eq!(linux_name("NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n"), "Ubuntu 24.04.1 LTS");
        assert_eq!(linux_name("NAME=x"), "Linux");
        assert_eq!(mac_name("<key>ProductVersion</key>\n\t<string>15.4</string>"), "macOS 15.4");
        assert_eq!(mac_name(""), "macOS");
    }
}
