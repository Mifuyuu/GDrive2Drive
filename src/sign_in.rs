//! Signing in to Google with the user's own browser, and keeping the sign-in.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::drive::{Error, Failed, encode};
use crate::http::{Answer, Body, Http};
use crate::win;

const SCOPE: &str = "https://www.googleapis.com/auth/drive";

/// Where Google is. Tests have their own.
#[derive(Clone)]
pub struct Google {
    pub sign_in: String,
    pub token: String,
    pub api: String,
}

impl Default for Google {
    fn default() -> Google {
        Google {
            sign_in: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            api: "https://www.googleapis.com".into(),
        }
    }
}

/// What Google calls an OAuth client: it names the app that asks for access.
#[derive(Clone, Serialize, Deserialize)]
pub struct Client {
    #[serde(rename = "client_id")]
    pub id: String,
    #[serde(rename = "client_secret")]
    pub secret: String,
}

impl Client {
    /// Reads the file that Google's "Download JSON" gives.
    pub fn from_download(json: &str) -> Result<Client, &'static str> {
        let file: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        if file["web"].is_object() {
            return Err("This key is for a website. Create one of the type Desktop app.");
        }
        serde_json::from_value(file["installed"].clone())
            .ok()
            .filter(|client: &Client| !client.id.is_empty() && !client.secret.is_empty())
            .ok_or("This is not the file Google gives for a Desktop app.")
    }
}

/// A sign-in. It is kept in Windows Credential Manager only.
#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    #[serde(flatten)]
    pub client: Client,
    pub refresh_token: String,
}

impl Account {
    pub fn saved(entry: &str) -> Result<Account, String> {
        win::read_secret(entry)
            .map_err(|e| format!("Windows Credential Manager: {e}"))?
            .and_then(|text| serde_json::from_str(&text).ok())
            .ok_or_else(|| "The saved sign-in cannot be read. Use another key.".into())
    }

    pub fn save(&self, entry: &str) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        win::write_secret(entry, &text).map_err(|e| format!("Windows Credential Manager: {e}"))
    }
}

/// Asks Google for a token, with the fields that say what for.
pub fn ask_token(
    http: &Http,
    google: &Google,
    client: &Client,
    fields: &[(&str, &str)],
) -> Result<Value, Failed> {
    let client = [("client_id", client.id.as_str()), ("client_secret", client.secret.as_str())];
    let form: Vec<String> = (client.iter().chain(fields))
        .map(|(name, value)| format!("{name}={}", encode(value)))
        .collect();
    let form = form.join("&");
    let headers = ["Content-Type: application/x-www-form-urlencoded".to_string()];
    let body = Body::Bytes(form.as_bytes());
    let sent = http.send("POST", &google.token, &headers, body, Answer::Text);
    let mut answer = sent.map_err(Failed::lost)?;
    let bytes = answer.whole(1 << 20).map_err(Failed::lost)?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if answer.status == 200 && value["access_token"].is_string() {
        return Ok(value);
    }
    let error = value["error"].as_str().unwrap_or_default();
    Err(match (answer.status, error) {
        (_, "invalid_grant" | "invalid_client" | "unauthorized_client" | "deleted_client") => {
            Failed::for_good(Error::SignIn)
        }
        (status @ (200 | 429 | 500..=599), _) => {
            Failed::lost(std::io::Error::other(format!("it is busy ({status})")))
        }
        (status, _) => Failed::for_good(Error::Other(format!(
            "Google refused the sign-in ({status}). {error}"
        ))),
    })
}

/// Signs in with the user's browser, which `open` shows a page in, and waits for it to come back
/// to an address on this PC.
pub fn sign_in(
    google: &Google,
    client: &Client,
    open: &dyn Fn(&str),
    cancel: &AtomicBool,
) -> Result<Account, String> {
    let http = Http::new().map_err(|e| e.to_string())?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    // `state` ties the answer to this request, and the verifier the code to this program.
    let (state, verifier) = (win::random_hex(), win::random_hex());
    let back = format!("http://127.0.0.1:{port}");
    open(&format!(
        "{}?response_type=code&access_type=offline&prompt=consent&client_id={}&redirect_uri={}\
         &scope={}&state={state}&code_challenge_method=S256&code_challenge={}",
        google.sign_in,
        encode(&client.id),
        encode(&back),
        encode(SCOPE),
        base64url(&win::sha256(verifier.as_bytes())),
    ));
    let until = Instant::now() + Duration::from_secs(15 * 60);
    let (mut browser, code) = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("It was cancelled.".into());
        }
        if Instant::now() > until {
            return Err("Nothing came back from the browser in 15 minutes.".into());
        }
        let Ok((stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if let Some(found) = redirected(stream, &state) {
            break found;
        }
    };
    let account = code.and_then(|code| {
        let fields = [
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", back.as_str()),
            ("code_verifier", verifier.as_str()),
        ];
        let token = ask_token(&http, google, client, &fields).map_err(|f| f.error.to_string())?;
        // Google lets the user leave out what was asked for.
        if !token["scope"].as_str().unwrap_or_default().split(' ').any(|scope| scope == SCOPE) {
            return Err("Access to Google Drive was not allowed. Sign in again and allow it.".into());
        }
        let refresh_token = token["refresh_token"].as_str().unwrap_or_default().to_string();
        if refresh_token.is_empty() {
            return Err("Google gave no lasting sign-in.".into());
        }
        Ok(Account { client: client.clone(), refresh_token })
    });
    let page = page(account.as_ref().err().map(String::as_str));
    let _ = write!(
        browser,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    account
}

/// The code or the refusal in a request, if it is the one that Google sends the browser to.
fn redirected(mut stream: TcpStream, state: &str) -> Option<(TcpStream, Result<String, String>)> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut head = Vec::new();
    let mut buffer = [0; 2048];
    while !head.windows(4).any(|end| end == b"\r\n\r\n") && head.len() < 64 << 10 {
        match stream.read(&mut buffer) {
            Ok(read @ 1..) => head.extend(&buffer[..read]),
            _ => break,
        }
    }
    let head = String::from_utf8_lossy(&head);
    let query = head.strip_prefix("GET /?").and_then(|rest| rest.split(' ').next());
    let query = query.unwrap_or_default();
    let value = |name: &str| {
        let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
        pairs.find(|(key, _)| *key == name).map(|(_, value)| decode(value))
    };
    if value("state").as_deref() != Some(state) {
        let _ = stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return None;
    }
    let code = value("code").ok_or_else(|| match value("error").as_deref() {
        Some("access_denied") | None => "Access was not allowed.".to_string(),
        Some(error) => format!("Google says: {error}"),
    });
    Some((stream, code))
}

/// What the browser shows at the end.
fn page(problem: Option<&str>) -> String {
    let (title, class, text) = match problem {
        None => (
            "You’re signed in",
            "ok",
            "<p>GDrive2Drive is connecting your drive now. You can close this tab.</p>".to_string(),
        ),
        Some(problem) => {
            let safe = problem.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let text = "<p>Go back to GDrive2Drive and sign in again. You can close this tab.</p>";
            ("Sign-in didn’t finish", "", format!("{text}\n<p class=\"why\">{safe}</p>"))
        }
    };
    include_str!("../assets/signed-in.html")
        .replace("{title}", title)
        .replace("{class}", class)
        .replace("{text}", &text)
}

pub fn decode(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        let hex = tail.get(..2).filter(|_| *first == b'%');
        let coded = hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        bytes.push(coded.unwrap_or(if *first == b'+' { b' ' } else { *first }));
        rest = if coded.is_some() { &tail[2..] } else { tail };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn base64url(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            text.push(SET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    #[test]
    fn only_the_file_of_a_desktop_client_is_taken() {
        let good = r#"{"installed":{"client_id":"1-a","project_id":"p","client_secret":"s"}}"#;
        let client = Client::from_download(good).unwrap();
        assert_eq!((client.id.as_str(), client.secret.as_str()), ("1-a", "s"));
        let web = good.replace("installed", "web");
        let half = r#"{"installed":{"client_id":"1-a"}}"#;
        let empty = r#"{"installed":{"client_id":"1-a","client_secret":""}}"#;
        for bad in [web.as_str(), "", "{}", half, empty] {
            assert!(Client::from_download(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn text_for_addresses_is_coded_as_the_standards_say() {
        for (plain, coded) in [("", ""), ("f", "Zg"), ("fo", "Zm8"), ("foo", "Zm9v")] {
            assert_eq!(base64url(plain.as_bytes()), coded);
        }
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(encode("a b/ก"), "a%20b%2F%E0%B8%81");
        assert_eq!(decode("a+b%2F%E0%B8%81%"), "a b/ก%");
    }

    fn get(address: &str) -> String {
        let http = Http::new().unwrap();
        let mut answer = http.send("GET", address, &[], Body::Empty, Answer::RawFollowed).unwrap();
        String::from_utf8(answer.whole(1 << 20).unwrap()).unwrap()
    }

    #[test]
    fn signing_in_goes_through_the_browser_and_back() {
        let fake = Fake::start();
        let client = Client { id: "id".into(), secret: "s&cret".into() };
        let go = |open: &(dyn Fn(String) -> String + Sync)| {
            let page = std::sync::Mutex::new(None);
            let result = std::thread::scope(|threads| {
                let open = |address: &str| {
                    let address = address.to_string();
                    let page = &page;
                    threads.spawn(move || *page.lock().unwrap() = Some(open(address)));
                };
                sign_in(&fake.google, &client, &open, &AtomicBool::new(false))
            });
            (result, page.into_inner().unwrap().unwrap())
        };
        let (account, page) = go(&|address| {
            // A stranger's request, and a wrong `state`, must not end the sign-in.
            let back = decode(address.split("redirect_uri=").nth(1).unwrap());
            let back = back.split('&').next().unwrap();
            get(&format!("{back}/favicon.ico"));
            get(&format!("{back}/?state=wrong&code=stolen"));
            get(&address)
        });
        let account = account.unwrap();
        assert_eq!(account.refresh_token, "refresh");
        assert!(page.contains("You’re signed in") && page.contains(r#"class="ok""#), "{page}");

        fake.state().refuse_sign_in = Some("access_denied".into());
        let (refused, page) = go(&|address| get(&address));
        assert_eq!(refused.err().unwrap(), "Access was not allowed.");
        assert!(page.contains("Sign-in didn’t finish"));
        fake.state().refuse_sign_in = Some("<script>".into());
        let (_, page) = go(&|address| get(&address));
        assert!(page.contains("&lt;script&gt;") && !page.contains("<script>"), "{page}");
        fake.state().refuse_sign_in = None;

        fake.state().scope = "openid".into();
        let (partly, _) = go(&|address| get(&address));
        assert!(partly.err().unwrap().contains("was not allowed"));

        let cancelled = sign_in(&fake.google, &client, &|_| {}, &AtomicBool::new(true));
        assert!(cancelled.is_err());
    }

    #[test]
    fn a_sign_in_is_kept_in_credential_manager() {
        let entry = format!("GDrive2Drive-test-account-{}", std::process::id());
        assert!(Account::saved(&entry).is_err());
        let client = Client { id: "id".into(), secret: "secret".into() };
        Account { client, refresh_token: "r".repeat(512) }.save(&entry).unwrap();
        let account = Account::saved(&entry).unwrap();
        assert_eq!((account.client.id.as_str(), account.refresh_token.len()), ("id", 512));
        win::delete_secret(&entry).unwrap();
    }
}
