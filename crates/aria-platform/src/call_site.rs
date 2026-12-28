//! Which website an app's call is on, told from the address its main window
//! shows. An address never leaves this module, not even in a log line.

use crate::app_audio::App;

#[cfg(target_os = "macos")]
mod macos;

/// The name of the call site in the main window of `app`. Another window may
/// show an old call, so it never counts. `None` when no site is found there. It
/// may wait seconds for an app that hangs.
#[cfg(target_os = "macos")]
pub fn name_of(app: &App) -> Option<&'static str> {
    site_at(&macos::main_window_address(app)?)
}

#[cfg(not(target_os = "macos"))]
pub fn name_of(_: &App) -> Option<&'static str> {
    None
}

/// Any page can pick its own address, so only the forms that a site gives its
/// calls count.
#[cfg(any(target_os = "macos", test))]
fn site_at(address: &str) -> Option<&'static str> {
    let (scheme, rest) = address.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let page = rest.split(['?', '#']).next()?;
    // The whole authority, so a user name or a port matches no host.
    let (host, path) = page.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let path: Vec<_> = path.strip_suffix('/').unwrap_or(path).split('/').collect();
    match (host.as_str(), path.as_slice()) {
        ("meet.google.com", [code]) if is_meet_code(code) => Some("Google Meet"),
        ("teams.microsoft.com", ["meet", meeting]) if is_number(meeting) => Some("Microsoft Teams"),
        ("teams.microsoft.com", ["l", "meetup-join", chat, message])
            if !chat.is_empty() && !message.is_empty() =>
        {
            Some("Microsoft Teams")
        }
        (host, ["wc", meeting, "join" | "start"]) if is_zoom(host) && is_number(meeting) => {
            Some("Zoom")
        }
        _ => None,
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_meet_code(code: &str) -> bool {
    let mut parts = code.split('-');
    let is_long = |part: Option<&str>, length| {
        part.is_some_and(|part| {
            part.len() == length && part.bytes().all(|it| it.is_ascii_lowercase())
        })
    };
    [3, 4, 3]
        .into_iter()
        .all(|length| is_long(parts.next(), length))
        && parts.next().is_none()
}

#[cfg(any(target_os = "macos", test))]
fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|it| it.is_ascii_digit())
}

/// A company can have its own subdomain.
#[cfg(any(target_os = "macos", test))]
fn is_zoom(host: &str) -> bool {
    let is_label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|it| it.is_ascii_alphanumeric() || it == b'-')
    };
    host == "zoom.us"
        || host
            .strip_suffix(".zoom.us")
            .is_some_and(|subdomain| subdomain.split('.').all(is_label))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEET: Option<&str> = Some("Google Meet");
    const ZOOM: Option<&str> = Some("Zoom");
    const TEAMS: Option<&str> = Some("Microsoft Teams");

    #[test]
    fn only_the_address_of_a_call_names_its_site() {
        for (address, site) in [
            ("https://meet.google.com/abc-defg-hij", MEET),
            ("https://meet.google.com/abc-defg-hij/", MEET),
            ("https://meet.google.com/abc-defg-hij?authuser=1#x", MEET),
            ("HTTPS://Meet.Google.com/abc-defg-hij", MEET),
            ("https://meet.google.com/ABC-DEFG-HIJ", None),
            ("https://meet.google.com", None),
            ("https://meet.google.com/", None),
            ("https://meet.google.com/landing", None),
            ("https://meet.google.com/new", None),
            ("https://meet.google.com/abc-defg-hij//", None),
            ("https://meet.google.com/abc-defg-hij/more", None),
            ("https://meet.google.com/abc-defg", None),
            ("https://meet.google.com/abc--hij", None),
            ("https://meet.google.com/how-it-works", None),
            ("https://meet.google.com/abcd-efg-hij", None),
            ("https://meet.google.com/abc-defg-hij-klm", None),
            ("https://meet.google.com//abc-defg-hij", None),
            ("http://meet.google.com/abc-defg-hij", None),
            ("https://meet.google.com:443/abc-defg-hij", None),
            ("https://meet.google.com:8443/abc-defg-hij", None),
            ("https://meet.google.com./abc-defg-hij", None),
            ("https://meet.google.com.evil.com/abc-defg-hij", None),
            ("https://meet.google.com@evil.com/abc-defg-hij", None),
            ("https://evil.com@meet.google.com/abc-defg-hij", None),
            ("https://evilmeet.google.com/abc-defg-hij", None),
            ("https://evil.com/meet.google.com/abc-defg-hij", None),
            (
                "https://evil.com/?https://meet.google.com/abc-defg-hij",
                None,
            ),
            (
                "https://evil.com#https://meet.google.com/abc-defg-hij",
                None,
            ),
            ("https://meet.google.com\\@evil.com/abc-defg-hij", None),
            ("view-source:https://meet.google.com/abc-defg-hij", None),
            ("https://zoom.us/wc/84512345678/join", ZOOM),
            ("https://app.zoom.us/wc/84512345678/start?fromPWA=1", ZOOM),
            ("https://acme.zoom.us/wc/84512345678/join/", ZOOM),
            ("https://app.zoom.us/wc", None),
            ("https://app.zoom.us/wc/home", None),
            ("https://app.zoom.us/wc/84512345678", None),
            ("https://app.zoom.us/wc/84512345678/leave", None),
            ("https://app.zoom.us/wc/someone/join", None),
            ("https://zoom.us/j/84512345678", None),
            ("https://evilzoom.us/wc/84512345678/join", None),
            ("https://.zoom.us/wc/84512345678/join", None),
            ("https://zoom.us.evil.com/wc/84512345678/join", None),
            ("https://evil.com\\.zoom.us/wc/84512345678/join", None),
            ("https://evil.com?.zoom.us/wc/84512345678/join", None),
            ("https://evil.com#.zoom.us/wc/84512345678/join", None),
            ("https://me@app.zoom.us/wc/84512345678/join", None),
            ("https://app.zoom.us:444/wc/84512345678/join", None),
            ("http://app.zoom.us/wc/84512345678/join", None),
            (
                "https://teams.microsoft.com/l/meetup-join/19%3ameeting_a%40thread.v2/0?context=b",
                TEAMS,
            ),
            (
                "https://teams.microsoft.com/meet/264556145032712?p=a",
                TEAMS,
            ),
            ("https://teams.microsoft.com/", None),
            ("https://teams.microsoft.com/v2/", None),
            ("https://teams.microsoft.com/meet/", None),
            ("https://teams.microsoft.com/l/meetup-join/", None),
            ("https://teams.microsoft.com/l/meeting/new", None),
            ("https://teams.microsoft.com/l/chat/19%3aa/0", None),
            ("https://teams.microsoft.com.evil.com/meet/264556", None),
            ("https://teams.microsoft.com@evil.com/meet/264556", None),
            ("file:///Users/me/meet.google.com/abc-defg-hij", None),
            ("abc-defg-hij", None),
            ("", None),
        ] {
            assert_eq!(site_at(address), site, "{address}");
        }
    }

    #[test]
    #[ignore = "reads the main window of the running app that CALL_APP names by its bundle ID"]
    fn a_running_app_names_its_call_site() {
        let id = std::env::var("CALL_APP").unwrap();
        let name = id.clone();
        println!("{:?}", name_of(&App { id, name }));
    }
}
