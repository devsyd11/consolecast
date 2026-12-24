//! One-time lookup of the PSN account ID, the same way chiaki-ng does it:
//! the user signs in on Sony's own page, and the address they land on holds
//! a code we trade for the ID. The page opens in our sign-in window (see
//! `signin.rs`), or in their browser, and then they paste that address.
//! We never read their password.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

// Public Remote Play client credentials, as used by chiaki-ng.
const CLIENT_ID: &str = "ba495a24-818c-472b-b12d-ff231c1b5745";
const CLIENT_SECRET: &str = "mvaiZkRsAsI1IBkY";
const TOKEN_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/token";
pub const REDIRECT: &str = "https://remoteplay.dl.playstation.net/remoteplay/redirect";
const SCOPE: &str = "psn:clientapp referenceDataService:countryConfig.read \
pushNotification:webSocket.desktop.connect sessionManager:remotePlaySession.system.update";

pub fn login_url() -> String {
    format!(
        "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/authorize?service_entity=urn:service-entity:psn\
&response_type=code&client_id={CLIENT_ID}&redirect_uri={REDIRECT}&scope={}\
&request_locale=en_US&ui=pr&service_logo=ps&layout_type=popup&smcid=remoteplay&prompt=always&PlatformPrivacyWs1=minimal&",
        SCOPE.replace(' ', "%20")
    )
}

/// Accepts the whole redirect address (…/redirect?code=XXXX&cid=…) or just the code.
fn extract_code(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        bail!("Paste the address of the page you landed on after signing in");
    }
    if !input.contains("://") && !input.contains('=') {
        return Ok(input.to_string());
    }
    let query = input.split_once('?').map(|(_, q)| q).unwrap_or(input);
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix("code="))
        .map(|c| c.to_string())
        .filter(|c| !c.is_empty())
        .ok_or_else(|| anyhow!("That address has no sign-in code in it. Sign in again and copy the address once the page has loaded."))
}

/// Whether Sony's landing address holds a sign-in code.
pub fn has_code(url: &str) -> bool {
    extract_code(url).is_ok()
}

fn basic_auth() -> String {
    format!("Basic {}", B64.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}")))
}

/// Returns the 8-byte account id (little-endian user_id).
pub fn account_id_from_redirect(input: &str) -> Result<[u8; 8]> {
    let code = extract_code(input)?;
    let auth = basic_auth();

    let token: serde_json::Value = ureq::post(TOKEN_URL)
        .header("Authorization", &auth)
        .send_form([
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("scope", SCOPE),
            ("redirect_uri", REDIRECT),
        ])
        .context("Sony's sign-in server refused the code (it may have expired — sign in again)")?
        .body_mut()
        .read_json()?;
    let access = token["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("Sony didn't return a token"))?;

    let info: serde_json::Value = ureq::get(&format!("{TOKEN_URL}/{access}"))
        .header("Authorization", &auth)
        .call()
        .context("Couldn't read the account info from Sony")?
        .body_mut()
        .read_json()?;
    let user_id: u64 = info["user_id"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("Sony didn't return an account id"))?;
    Ok(user_id.to_le_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_from_full_url() {
        let url = "https://remoteplay.dl.playstation.net/remoteplay/redirect?code=AbC123&cid=xyz";
        assert_eq!(extract_code(url).unwrap(), "AbC123");
    }

    #[test]
    fn bare_code() {
        assert_eq!(extract_code("  AbC123 ").unwrap(), "AbC123");
    }

    #[test]
    fn url_without_code_is_an_error() {
        assert!(extract_code("https://remoteplay.dl.playstation.net/remoteplay/redirect?cid=1").is_err());
        assert!(!has_code("https://remoteplay.dl.playstation.net/remoteplay/redirect?error=login_required"));
    }
}
