//! What a CLI offers is checked before anyone sees it. A CLI can be
//! replaced or misconfigured, so only the provider's own pages pass, and an
//! authorization page must call back to the CLI on this computer.
//!
//! The checks are strict by construction: anything outside printable ASCII,
//! any escape that is not two hex digits, and any variation of the origin
//! fails, rather than being normalized into something that passes.

const CODEX_ORIGIN: &str = "https://auth.openai.com/";
const CODEX_AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize?";

/// The callbacks Codex can bind for a browser sign-in.
const CODEX_CALLBACKS: &[&str] = &[
    "http://127.0.0.1:1455/auth/callback",
    "http://127.0.0.1:1457/auth/callback",
];

/// Parameters that decide where the authorization goes or who it is for. A
/// second copy could mean one thing to Aria and another to the provider.
const SECURITY_PARAMETERS: &[&str] = &[
    "state",
    "redirect_uri",
    "client_id",
    "code_challenge",
    "response_type",
];

/// Whether `url` is Codex's authorization page with a callback to the CLI.
pub(super) fn validate_codex_auth_url(url: &str) -> bool {
    if !url.bytes().all(|byte| byte.is_ascii_graphic()) || url.contains('#') {
        return false;
    }
    let Some(query) = url.strip_prefix(CODEX_AUTHORIZE) else {
        return false;
    };
    let Some(parameters) = parameters(query) else {
        return false;
    };
    let values = |name: &'static str| {
        parameters
            .iter()
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    SECURITY_PARAMETERS
        .iter()
        .all(|name| values(name).count() <= 1)
        && values("state").any(|state| !state.is_empty())
        && values("redirect_uri").any(|redirect| CODEX_CALLBACKS.contains(&redirect))
}

/// Whether `url` is a page on Codex's authorization origin, with nothing
/// but a plain path after it.
pub(super) fn validate_codex_device_page(url: &str) -> bool {
    url.strip_prefix(CODEX_ORIGIN).is_some_and(|path| {
        !path.is_empty()
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte))
    })
}

/// Whether `code` is a one-time code a person can type: 1 to 32 characters,
/// uppercase letters and digits in groups joined by single hyphens.
pub(super) fn validate_user_code(code: &str) -> bool {
    (1..=32).contains(&code.len())
        && code.split('-').all(|group| {
            !group.is_empty()
                && group
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        })
}

/// Each `key=value` pair, both decoded. `None` for an empty pair, a bad
/// escape, or a decoded control character.
fn parameters(query: &str) -> Option<Vec<(String, String)>> {
    query
        .split('&')
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((decode(key).filter(|key| !key.is_empty())?, decode(value)?))
        })
        .collect()
}

fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let high = hex(*bytes.get(index + 1)?)?;
            let low = hex(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded)
        .ok()
        .filter(|decoded| !decoded.chars().any(char::is_control))
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_X&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&scope=openid&code_challenge=c&code_challenge_method=S256&state=s1";

    #[test]
    fn codex_s_authorization_page_with_its_callback_passes() {
        assert!(validate_codex_auth_url(AUTH_URL));
        assert!(validate_codex_auth_url(
            &AUTH_URL.replace("%3A1455", "%3A1457")
        ));
        assert!(validate_codex_auth_url(
            "https://auth.openai.com/oauth/authorize?state=s&redirect_uri=http://127.0.0.1:1455/auth/callback"
        ));
    }

    #[test]
    fn any_other_authorization_link_fails() {
        let forged = [
            AUTH_URL.replace("https://", "http://"),
            AUTH_URL.replace("auth.openai.com", "auth.openai.com.evil.example"),
            AUTH_URL.replace("auth.openai.com", "evil.example"),
            AUTH_URL.replace("auth.openai.com", "AUTH.openai.com"),
            AUTH_URL.replace("auth.openai.com", "auth.openai.com:443"),
            AUTH_URL.replace("auth.openai.com", "auth.openai.com:8443"),
            AUTH_URL.replace("auth.openai.com", "user@auth.openai.com"),
            AUTH_URL.replace("/oauth/authorize", "/oauth/authorize/"),
            AUTH_URL.replace("/oauth/authorize", "/oauth/other"),
            AUTH_URL.replace("/oauth/authorize", "/oauth/./authorize"),
            format!("{AUTH_URL}#fragment"),
            format!("{AUTH_URL}&state=s2"),
            format!("{AUTH_URL}&st%61te=s2"),
            format!("{AUTH_URL}&client_id=other"),
            format!("{AUTH_URL}&response_type=token"),
            format!("{AUTH_URL}&code_challenge=d"),
            format!("{AUTH_URL}&redirect_uri=x"),
            format!("{AUTH_URL}&&x=1"),
            format!("{AUTH_URL}&x=%zz"),
            format!("{AUTH_URL}&x=%4"),
            format!("{AUTH_URL}&x=%0a"),
            format!("{AUTH_URL}&x=%ff"),
            format!("{AUTH_URL} "),
            format!("{AUTH_URL}\n"),
            format!("{AUTH_URL}é"),
            AUTH_URL.replace("&state=s1", ""),
            AUTH_URL.replace("&state=s1", "&state="),
            AUTH_URL.replace("&state=s1", "&state"),
            AUTH_URL.replace(
                "redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&",
                "",
            ),
            AUTH_URL.replace("%3A1455", "%3A1456"),
            AUTH_URL.replace("%3A1455", "%3A80"),
            AUTH_URL.replace("%3A1455", ""),
            AUTH_URL.replace("127.0.0.1", "localhost"),
            AUTH_URL.replace("127.0.0.1", "evil.example"),
            AUTH_URL.replace("%2Fauth%2Fcallback", "%2Fauth%2Fcallback%2Fx"),
            AUTH_URL.replace("%2Fauth%2Fcallback", "%2Fother"),
            AUTH_URL.replace("http%3A%2F%2F127", "https%3A%2F%2F127"),
            AUTH_URL.replace("http%3A%2F%2F127", "http%3A%2F%2Fuser%40127"),
            AUTH_URL.replace("%2Fcallback", "%2Fcallback%3Fx%3D1"),
            AUTH_URL.replace("%2Fcallback", "%2Fcallback%23x"),
            AUTH_URL.replace("%2Fcallback", "%252Fcallback"),
        ];
        for url in forged {
            assert!(!validate_codex_auth_url(&url), "{url}");
        }
    }

    #[test]
    fn only_a_plain_page_on_codex_s_origin_is_a_device_page() {
        assert!(validate_codex_device_page(
            "https://auth.openai.com/codex/device"
        ));
        for url in [
            "http://auth.openai.com/codex/device",
            "https://auth.openai.com",
            "https://auth.openai.com/",
            "https://auth.openai.com.evil.example/codex/device",
            "https://auth.openai.com:443/codex/device",
            "https://user@auth.openai.com/codex/device",
            "https://evil.example/codex/device",
            "https://auth.openai.com/codex/device?code=ABCD",
            "https://auth.openai.com/codex/device#ABCD",
            "https://auth.openai.com/codex/%64evice",
            "https://auth.openai.com/codex/device\n",
            "https://auth.openai.com/codex/device ",
        ] {
            assert!(!validate_codex_device_page(url), "{url}");
        }
    }

    #[test]
    fn a_user_code_is_uppercase_groups_joined_by_single_hyphens() {
        for code in ["ABCD-1234", "A", "7", "AB-CD-EF", &"A".repeat(32)] {
            assert!(validate_user_code(code), "{code}");
        }
        for code in [
            "",
            "abcd-1234",
            "ABCD--1234",
            "-ABCD",
            "ABCD-",
            "AB CD",
            "ABCD_1234",
            "ÄBCD",
            "ABCD\n",
            &"A".repeat(33),
        ] {
            assert!(!validate_user_code(code), "{code}");
        }
    }
}
