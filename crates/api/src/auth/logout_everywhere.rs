//! The log-out settings that involve the identity provider
//! (docs/session-revocation.md, "Log out" and "Log out everywhere"): the
//! page that ends the provider's session in one browser, and the "Log out
//! everywhere" switch with the provider's end-session URL.
//!
//! Three settings, all read once at startup:
//!
//! - `LOGOUT_EVERYWHERE_ENABLED` (default false): the route answers `404`
//!   and `GET /auth/session` says `logoutEverywhereEnabled: false`.
//! - `SSO_END_SESSION_URL`: the provider's `end_session_endpoint`, given
//!   explicitly. OIDC discovery is lazy here (nothing at startup touches the
//!   network, `auth::oidc`), and `CoreProviderMetadata` does not carry the
//!   endpoint, so it is not derived. Required when the switch is on; a
//!   value that is not a plain `https` URL stops the api, switch or not.
//! - `SSO_BROWSER_LOGOUT_URL` (default unset): the provider's page that ends
//!   its session in this browser and nothing else, then returns to the site.
//!   Unset: `POST /auth/logout` ends the Distant Signal session only. The
//!   same rules for the URL, and it can't be the end-session URL, which logs
//!   the person out on every device. Only the two addresses are compared: the
//!   api can't see that some other page does the same, so whoever sets it has
//!   to check (docs/session-revocation.md, "Log out").

use std::time::Duration;

use anyhow::{Result, bail};
use openidconnect::url::Url;

/// Turns the route on (chart `api.logoutEverywhere.enabled`, default false).
pub const ENABLED_ENV: &str = "LOGOUT_EVERYWHERE_ENABLED";
/// The identity provider's end-session URL (chart
/// `api.logoutEverywhere.endSessionUrl`). Required with [`ENABLED_ENV`].
pub const END_SESSION_URL_ENV: &str = "SSO_END_SESSION_URL";

/// The identity provider's page that logs out this browser alone. Unset:
/// "Log out" leaves the provider's session as it is.
pub const BROWSER_LOGOUT_URL_ENV: &str = "SSO_BROWSER_LOGOUT_URL";

/// The longest URL accepted.
const MAX_URL_LEN: usize = 2048;

/// How long "Log out" waits to hear whether the provider's page answers. The
/// person is logged out of Distant Signal before this starts.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The settings. `Default` is off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogoutEverywhere {
    /// `Some` only when the feature is on (so it is never on without a URL).
    end_session_url: Option<String>,
    /// `Some` when "Log out" also ends the provider's session.
    browser_logout: Option<BrowserLogout>,
}

/// The provider's page for logging out one browser, with the client that
/// asks whether it answers.
#[derive(Debug, Clone)]
pub struct BrowserLogout {
    url: String,
    client: reqwest::Client,
    timeout: Duration,
}

impl PartialEq for BrowserLogout {
    fn eq(&self, other: &Self) -> bool {
        self.url == other.url
    }
}

impl Eq for BrowserLogout {}

impl BrowserLogout {
    fn new(url: String, timeout: Duration) -> Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            url,
            client,
            timeout,
        })
    }

    /// Where the site sends the browser.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Whether the page answers `2xx` in time. Asked without the visitor's
    /// cookies, so it ends nobody's session. The site can't tell from the
    /// browser: a navigation to a page that is down leaves the site.
    pub async fn reachable(&self) -> bool {
        let answer = self
            .client
            .get(&self.url)
            .timeout(self.timeout)
            .send()
            .await;
        match answer {
            Ok(response) if response.status().is_success() => true,
            Ok(response) => {
                tracing::warn!(
                    status = response.status().as_u16(),
                    "the identity provider's log-out page did not answer 2xx"
                );
                false
            }
            Err(err) => {
                tracing::warn!(
                    timed_out = err.is_timeout(),
                    "the identity provider's log-out page could not be reached"
                );
                false
            }
        }
    }
}

impl LogoutEverywhere {
    /// Reads [`ENABLED_ENV`] (default false; an unreadable value is false,
    /// with a warning, as for the other feature switches),
    /// [`END_SESSION_URL_ENV`] and [`BROWSER_LOGOUT_URL_ENV`].
    pub fn from_env() -> Result<Self> {
        let enabled = crate::data::trip_plan_live::env_bool(ENABLED_ENV, false);
        let url = std::env::var(END_SESSION_URL_ENV).ok();
        let browser_url = std::env::var(BROWSER_LOGOUT_URL_ENV).ok();
        Self::from_values(enabled, url.as_deref(), browser_url.as_deref())
    }

    /// [`Self::from_env`] without the environment. A blank URL is unset.
    pub fn from_values(
        enabled: bool,
        url: Option<&str>,
        browser_url: Option<&str>,
    ) -> Result<Self> {
        let set = |url: Option<&str>, name| {
            url.map(str::trim)
                .filter(|url| !url.is_empty())
                .map(|url| validate_url(name, url))
                .transpose()
        };
        let validated = set(url, END_SESSION_URL_ENV)?;
        let browser_url = set(browser_url, BROWSER_LOGOUT_URL_ENV)?;
        if browser_url.is_some() && browser_url == validated {
            bail!(
                "{BROWSER_LOGOUT_URL_ENV} is {END_SESSION_URL_ENV}, which logs the person out on \
                 every device"
            );
        }
        let browser_logout = browser_url
            .map(|url| BrowserLogout::new(url, PROBE_TIMEOUT))
            .transpose()?;
        if !enabled {
            return Ok(Self {
                end_session_url: None,
                browser_logout,
            });
        }
        let Some(end_session_url) = validated else {
            bail!("{ENABLED_ENV} is on but {END_SESSION_URL_ENV} is not set");
        };
        Ok(Self {
            end_session_url: Some(end_session_url),
            browser_logout,
        })
    }

    /// The provider's page for logging out one browser; `None` when "Log
    /// out" ends the Distant Signal session only.
    pub fn browser_logout(&self) -> Option<&BrowserLogout> {
        self.browser_logout.as_ref()
    }

    /// Whether the route is on.
    pub fn enabled(&self) -> bool {
        self.end_session_url.is_some()
    }

    /// The URL the browser is sent to; `None` while the feature is off.
    pub fn end_session_url(&self) -> Option<&str> {
        self.end_session_url.as_deref()
    }

    /// On, with `url`, for a test.
    #[cfg(test)]
    pub(crate) fn for_tests(url: &str) -> Self {
        Self {
            end_session_url: Some(url.to_string()),
            browser_logout: None,
        }
    }

    /// "Log out" goes on to `url` (any scheme), waiting `timeout` for it.
    #[cfg(test)]
    pub(crate) fn browser_logout_for_tests(url: &str, timeout: Duration) -> Self {
        Self {
            end_session_url: None,
            browser_logout: Some(BrowserLogout::new(url.to_string(), timeout).expect("client")),
        }
    }
}

/// A usable value for the setting `name`: absolute `https` with a host, no
/// user info, no query and no fragment (the frontend navigates to it as
/// given, and the provider needs no parameters). Returns the normalised form.
fn validate_url(name: &str, raw: &str) -> Result<String> {
    if raw.len() > MAX_URL_LEN {
        bail!("{name} is longer than {MAX_URL_LEN} bytes");
    }
    let url = match Url::parse(raw) {
        Ok(url) => url,
        Err(err) => bail!("{name} is not a URL: {err}"),
    };
    if url.scheme() != "https" {
        bail!("{name} must be an https URL");
    }
    if url.host_str().is_none_or(str::is_empty) {
        bail!("{name} must have a host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("{name} must not carry a user name or password");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("{name} must have no query or fragment");
    }
    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://ds-sso.cursed.solutions/application/o/distant-signal/end-session/";

    #[test]
    fn off_by_default_and_with_no_url() {
        assert!(!LogoutEverywhere::default().enabled());
        assert_eq!(LogoutEverywhere::default().end_session_url(), None);
        let off = LogoutEverywhere::from_values(false, None, None).expect("off");
        assert!(!off.enabled());
    }

    #[test]
    fn a_valid_url_with_the_switch_on_enables_it_unchanged() {
        let on = LogoutEverywhere::from_values(true, Some(URL), None).expect("on");
        assert!(on.enabled());
        assert_eq!(on.end_session_url(), Some(URL));
    }

    #[test]
    fn the_switch_off_keeps_the_feature_off_even_with_a_url() {
        let off = LogoutEverywhere::from_values(false, Some(URL), None).expect("off");
        assert!(!off.enabled());
        assert_eq!(off.end_session_url(), None);
    }

    #[test]
    fn on_without_a_url_refuses_to_start() {
        assert!(LogoutEverywhere::from_values(true, None, None).is_err());
        assert!(LogoutEverywhere::from_values(true, Some("  "), None).is_err());
    }

    #[test]
    fn a_bad_url_refuses_to_start_even_with_the_switch_off() {
        assert!(
            LogoutEverywhere::from_values(false, Some("http://sso.example/end/"), None).is_err()
        );
    }

    #[test]
    fn only_a_plain_https_url_is_accepted() {
        for bad in [
            "",
            "not a url",
            "http://ds-sso.cursed.solutions/end-session/",
            "//ds-sso.cursed.solutions/end-session/",
            "/application/o/distant-signal/end-session/",
            "javascript:alert(1)",
            "https://",
            "https://user:pass@ds-sso.cursed.solutions/end-session/",
            "https://ds-sso.cursed.solutions/end-session/?state=x",
            "https://ds-sso.cursed.solutions/end-session/#frag",
            "https://ds-sso.cursed.solutions/end-session/?",
        ] {
            assert!(
                validate_url(END_SESSION_URL_ENV, bad).is_err(),
                "{bad:?} accepted"
            );
        }
        assert_eq!(validate_url(END_SESSION_URL_ENV, URL).expect("valid"), URL);
    }

    const BROWSER_URL: &str = "https://sso.example.invalid/log-out/";

    #[test]
    fn the_browser_log_out_page_is_separate_from_the_switch() {
        for enabled in [false, true] {
            let both = LogoutEverywhere::from_values(enabled, Some(URL), Some(BROWSER_URL))
                .expect("both URLs");
            assert_eq!(both.enabled(), enabled);
            assert_eq!(
                both.browser_logout().map(BrowserLogout::url),
                Some(BROWSER_URL)
            );
        }
        let blank = LogoutEverywhere::from_values(false, None, Some(" ")).expect("blank");
        assert_eq!(blank.browser_logout(), None);
    }

    #[test]
    fn a_bad_browser_log_out_page_refuses_to_start() {
        for bad in ["http://sso.example/log-out/", "/log-out/", URL] {
            assert!(
                LogoutEverywhere::from_values(false, Some(URL), Some(bad)).is_err(),
                "{bad:?} accepted"
            );
        }
    }
}
