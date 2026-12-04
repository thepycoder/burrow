//! Speech to text for the composer's dictation button.
//!
//! The daemon forwards a recording to an OpenAI-compatible
//! `POST {url}/audio/transcriptions` (OpenAI, Mistral's Voxtral, or a local
//! server) instead of running a model itself: nothing is loaded while nobody
//! dictates, and the phone and the desktop share one setup.
//!
//! Configuration, first match wins for each field: `config.toml`'s
//! `[dictation]`, then `BURROW_STT_URL` / `BURROW_STT_MODEL` /
//! `BURROW_STT_API_KEY`, then the provider whose key is set: `OPENAI_API_KEY`,
//! else `MISTRAL_API_KEY`. An https API without a key leaves dictation off
//! (the Snapshot doesn't list it). The key is never logged or printed, and
//! never sent over plain http to another machine.
//!
//! The HTTP client is `ureq` (blocking, rustls), run in `spawn_blocking`: it
//! adds far fewer crates than an async client, and a dictation is one
//! request every now and then.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use burrow_adapter::tool_summary::truncate_chars;
use burrow_protocol::MAX_AUDIO_BYTES;
use serde::Deserialize;

use crate::config::DictationConfig;

/// A speech-to-text API whose defaults Burrow knows.
struct Known {
    name: &'static str,
    url: &'static str,
    model: &'static str,
    key_env: &'static str,
}

/// In auto-detection order.
const KNOWN: [Known; 2] = [
    Known {
        name: "OpenAI",
        url: "https://api.openai.com/v1",
        model: "gpt-4o-mini-transcribe",
        key_env: "OPENAI_API_KEY",
    },
    Known {
        name: "Mistral",
        url: "https://api.mistral.ai/v1",
        model: "voxtral-mini-latest",
        key_env: "MISTRAL_API_KEY",
    },
];

/// Model asked of other OpenAI-compatible servers when none is configured:
/// the name most of them accept.
const GENERIC_MODEL: &str = "whisper-1";

/// A whole transcription, upload included. Recordings run up to an hour
/// (~11 MB as Opus, 24 MB at most); short ones come back in a second or two,
/// an hour's can take a minute or more.
const TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest answer read from the API: a transcript is a few KiB.
const MAX_ANSWER_BYTES: u64 = 1024 * 1024;

const NO_KEY: &str = "no API key: set OPENAI_API_KEY or [dictation] in config.toml";

/// Where recordings go. `Debug` leaves the key out.
#[derive(Clone, PartialEq, Eq)]
pub struct Provider {
    /// Base URL, without a trailing slash.
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// Where the key came from, e.g. "key from env OPENAI_API_KEY": safe to
    /// print.
    pub key_source: String,
}

impl fmt::Debug for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provider")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("key_source", &self.key_source)
            .finish_non_exhaustive()
    }
}

impl Provider {
    /// For error messages: "OpenAI", "Mistral", or the server's host.
    fn name(&self) -> &str {
        known(&self.url).map_or_else(|| host(&self.url), |k| k.name)
    }
}

/// The configured provider, or why dictation is off.
pub type Setup = Result<Provider, String>;

/// One line for `burrowd doctor` and the startup log (never the key).
pub fn describe(setup: &Setup) -> String {
    match setup {
        Ok(p) => format!("{} (model {}, {})", p.url, p.model, p.key_source),
        Err(why) => format!("off ({why})"),
    }
}

/// [`resolve`] with the process environment.
pub fn from_env(file: Option<&DictationConfig>) -> Setup {
    resolve(file, |name| std::env::var(name).ok())
}

/// Combines `config.toml`'s `[dictation]` with the environment (`env` looks a
/// variable up), first match winning per field (see the module docs). A key
/// without a URL is for the provider whose variable holds it, else OpenAI's
/// API; a URL without a key takes the matching provider's variable, or none
/// for a server on this machine or a plain-http one.
pub fn resolve(file: Option<&DictationConfig>, env: impl Fn(&str) -> Option<String>) -> Setup {
    let file = file.cloned().unwrap_or_default();
    if file.enabled == Some(false) {
        return Err("disabled in config.toml".into());
    }
    let env = |name: &str| nonblank(env(name));
    let in_env = |var: &str| format!("key from env {var}");
    let key_env = nonblank(file.api_key_env);
    let mut key = match (nonblank(file.api_key), &key_env) {
        (Some(k), _) => Some((k, "key from config.toml".to_string())),
        (None, Some(var)) => match env(var) {
            Some(k) => Some((k, in_env(var))),
            None => {
                return Err(format!(
                    "{var}, named by api_key_env in config.toml, is not set"
                ));
            }
        },
        (None, None) => env("BURROW_STT_API_KEY").map(|k| (k, in_env("BURROW_STT_API_KEY"))),
    };
    let url = match nonblank(file.url).or_else(|| env("BURROW_STT_URL")) {
        Some(url) => url.trim_end_matches('/').to_string(),
        // A key without a URL goes to the provider whose variable holds it
        // (a Mistral key never reaches OpenAI), else to OpenAI.
        None if key.is_some() => {
            let owner = KNOWN.iter().find(|p| key_env.as_deref() == Some(p.key_env));
            owner.unwrap_or(&KNOWN[0]).url.to_string()
        }
        None => {
            let (p, k) = KNOWN
                .iter()
                .find_map(|p| env(p.key_env).map(|k| (p, k)))
                .ok_or(NO_KEY)?;
            key = Some((k, in_env(p.key_env)));
            p.url.to_string()
        }
    };
    let plain = url.starts_with("http://");
    if !(plain || url.starts_with("https://")) {
        return Err(format!("the dictation URL {url:?} is not http(s)"));
    }
    let local = is_local(&url);
    let known = known(&url);
    if key.is_none() {
        key = known.and_then(|p| env(p.key_env).map(|k| (k, in_env(p.key_env))));
    }
    let (api_key, key_source) = match key {
        // Anyone on the way could read it.
        Some(_) if plain && !local => {
            return Err(format!(
                "won't send the API key to {url} over plain http: use https"
            ));
        }
        Some((k, source)) => (Some(k), source),
        None if local => (None, "no key (local server)".into()),
        // Plain http to another machine: the user's own server on their
        // network, which a cloud API never is.
        None if plain => (None, "no key".into()),
        None => return Err(format!("no API key for {url}: set api_key in [dictation]")),
    };
    let model = nonblank(file.model)
        .or_else(|| env("BURROW_STT_MODEL"))
        .unwrap_or_else(|| known.map_or(GENERIC_MODEL, |p| p.model).to_string());
    Ok(Provider {
        url,
        model,
        api_key,
        key_source,
    })
}

/// Blank counts as unset.
fn nonblank(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The host of `url`, without scheme, credentials, port or path.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    }
}

/// A server on this machine, which may well need no key.
fn is_local(url: &str) -> bool {
    let h = host(url).to_ascii_lowercase();
    h == "localhost" || h.ends_with(".localhost") || h.starts_with("127.") || h == "::1"
}

fn known(url: &str) -> Option<&'static Known> {
    let h = host(url);
    KNOWN.iter().find(|p| host(p.url).eq_ignore_ascii_case(h))
}

// ---------------------------------------------------------------- formats

/// Recording containers the transcription APIs accept. They tell them apart
/// by the file name's extension, so the daemon names the upload to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Wav,
    Webm,
    Ogg,
    Mp3,
    M4a,
    Flac,
}

impl Format {
    /// From a MIME type such as `audio/webm;codecs=opus`.
    pub fn from_mime(mime: &str) -> Option<Self> {
        let essence = mime.split(';').next().unwrap_or_default().trim();
        Some(match essence.to_ascii_lowercase().as_str() {
            "audio/wav" | "audio/wave" | "audio/x-wav" | "audio/vnd.wave" => Self::Wav,
            "audio/webm" | "video/webm" => Self::Webm,
            "audio/ogg" | "audio/opus" | "application/ogg" => Self::Ogg,
            "audio/mpeg" | "audio/mp3" => Self::Mp3,
            "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "video/mp4" => Self::M4a,
            "audio/flac" | "audio/x-flac" => Self::Flac,
            _ => return None,
        })
    }

    /// From the recording's first bytes ([`SNIFF_BYTES`] are enough).
    pub fn sniff(head: &[u8]) -> Option<Self> {
        let at = |i: usize, sig: &[u8]| head.get(i..i + sig.len()) == Some(sig);
        Some(if at(0, b"RIFF") && at(8, b"WAVE") {
            Self::Wav
        } else if at(0, b"OggS") {
            Self::Ogg
        } else if at(0, b"\x1a\x45\xdf\xa3") {
            // EBML: WebM, or Matroska, which the APIs read as WebM.
            Self::Webm
        } else if at(4, b"ftyp") {
            Self::M4a
        } else if at(0, b"fLaC") {
            Self::Flac
        } else if at(0, b"ID3") || is_mpeg_audio_frame(head) {
            Self::Mp3
        } else {
            return None;
        })
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Webm => "webm",
            Self::Ogg => "ogg",
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Flac => "flac",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Wav => "audio/wav",
            Self::Webm => "audio/webm",
            Self::Ogg => "audio/ogg",
            Self::Mp3 => "audio/mpeg",
            Self::M4a => "audio/mp4",
            Self::Flac => "audio/flac",
        }
    }
}

/// Bytes [`Format::sniff`] looks at.
pub const SNIFF_BYTES: usize = 12;

/// An MPEG audio frame header: 11 sync bits, then a layer other than the
/// reserved `00` that AAC's ADTS headers carry.
fn is_mpeg_audio_frame(head: &[u8]) -> bool {
    matches!(head, [0xFF, b, ..] if b & 0xE0 == 0xE0 && b & 0x06 != 0)
}

// ---------------------------------------------------------------- client

/// Why a transcription failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The client's fault: not base64, too large, not a recording.
    BadRequest(String),
    /// The provider's: unreachable, refused, or an odd answer.
    Backend(String),
}

/// Sends recordings to the provider, reusing its connection between
/// dictations.
pub struct Dictation {
    provider: Provider,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct Answer {
    text: String,
}

impl Dictation {
    pub fn new(provider: Provider) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            // Error answers carry the provider's explanation.
            .http_status_as_error(false)
            .user_agent(concat!("burrowd/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self { provider, agent }
    }

    /// Transcribes `audio` (standard base64) and returns the words, trimmed
    /// ("" for silence). `language` is an ISO-639-1 code, or "" to let the
    /// model detect it. Blocking: run it off the async executor.
    pub fn transcribe(
        &self,
        audio: String,
        mime: Option<&str>,
        language: &str,
    ) -> Result<String, Failure> {
        let language = language.trim().to_ascii_lowercase();
        // It goes into the form as is.
        if !language.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(Failure::BadRequest(format!(
                "the dictation language {language:?} is not a language code like \"en\""
            )));
        }
        let mut fields = vec![
            ("model", self.provider.model.as_str()),
            ("response_format", "json"),
        ];
        if !language.is_empty() {
            fields.push(("language", language.as_str()));
        }
        let boundary = format!("burrow-{}", ulid::Ulid::new());
        let body = form(&boundary, &fields, &audio, mime)?;
        drop(audio);

        let name = self.provider.name();
        let backend = |why: String| Failure::Backend(format!("{name}: {why}"));
        let mut req = self
            .agent
            .post(format!("{}/audio/transcriptions", self.provider.url))
            .content_type(format!("multipart/form-data; boundary={boundary}"));
        if let Some(key) = &self.provider.api_key {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        let mut resp = req.send(body).map_err(|e| match e {
            ureq::Error::Timeout(_) => backend(format!("no answer within {} s", TIMEOUT.as_secs())),
            e => backend(e.to_string()),
        })?;
        let status = resp.status();
        let text = resp
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_string()
            .map_err(|e| backend(format!("reading the answer: {e}")))?;
        if !status.is_success() {
            return Err(backend(
                error_message(&text).unwrap_or_else(|| format!("HTTP {status}")),
            ));
        }
        serde_json::from_str::<Answer>(&text)
            .map(|a| a.text.trim().to_string())
            .map_err(|_| backend(format!("unexpected answer {}", truncate_chars(&text, 120))))
    }
}

/// The `multipart/form-data` body: `fields`, then the recording as `file`,
/// named after its format. The base64 is decoded straight into the body, so
/// the audio is held once.
fn form(
    boundary: &str,
    fields: &[(&str, &str)],
    audio: &str,
    mime: Option<&str>,
) -> Result<Vec<u8>, Failure> {
    let too_large = || {
        Failure::BadRequest(format!(
            "the recording is larger than {} MiB",
            MAX_AUDIO_BYTES / (1024 * 1024)
        ))
    };
    let not_base64 =
        |e: base64::DecodeError| Failure::BadRequest(format!("the recording is not base64: {e}"));
    // Every 4 base64 characters carry 3 bytes: refuse before decoding.
    if audio.len() > MAX_AUDIO_BYTES.div_ceil(3) * 4 {
        return Err(too_large());
    }
    let format = match mime.and_then(Format::from_mime) {
        Some(f) => f,
        None => {
            let head_len = audio.len().min(SNIFF_BYTES / 3 * 4);
            let head = STANDARD
                .decode(&audio.as_bytes()[..head_len])
                .map_err(not_base64)?;
            Format::sniff(&head).ok_or_else(|| {
                Failure::BadRequest(
                    "not a recording dictation reads (WAV, WebM, Ogg, MP3, M4A or FLAC)".into(),
                )
            })?
        }
    };
    let mut head = String::new();
    for (name, value) in fields {
        head += &format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        );
    }
    head += &format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{}\"\r\nContent-Type: {}\r\n\r\n",
        format.extension(),
        format.mime()
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    let mut body = Vec::with_capacity(head.len() + audio.len() / 4 * 3 + tail.len());
    body.extend_from_slice(head.as_bytes());
    STANDARD.decode_vec(audio, &mut body).map_err(not_base64)?;
    match body.len() - head.len() {
        0 => return Err(Failure::BadRequest("the recording is empty".into())),
        n if n > MAX_AUDIO_BYTES => return Err(too_large()),
        _ => {}
    }
    body.extend_from_slice(tail.as_bytes());
    Ok(body)
}

/// The explanation in an error answer: OpenAI's `{"error": {"message"}}`,
/// Mistral's `{"message"}` or `{"detail"}`.
fn error_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let found = [
        v.pointer("/error/message"),
        v.get("message"),
        v.get("detail"),
        v.get("error"),
    ]
    .into_iter()
    .flatten()
    .next()?;
    let text = match found {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    Some(truncate_chars(&text, 300))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn file(f: impl FnOnce(&mut DictationConfig)) -> DictationConfig {
        let mut d = DictationConfig::default();
        f(&mut d);
        d
    }

    #[test]
    fn auto_detects_openai_then_mistral() {
        assert_eq!(resolve(None, env_of(&[])).unwrap_err(), NO_KEY);
        let p = resolve(None, env_of(&[("OPENAI_API_KEY", "sk-o")])).unwrap();
        assert_eq!(
            (p.url.as_str(), p.model.as_str(), p.api_key.as_deref()),
            (
                "https://api.openai.com/v1",
                "gpt-4o-mini-transcribe",
                Some("sk-o")
            )
        );
        assert_eq!(p.key_source, "key from env OPENAI_API_KEY");
        let p = resolve(None, env_of(&[("MISTRAL_API_KEY", "m")])).unwrap();
        assert_eq!(
            (p.url.as_str(), p.model.as_str(), p.api_key.as_deref()),
            (
                "https://api.mistral.ai/v1",
                "voxtral-mini-latest",
                Some("m")
            )
        );
        let both = env_of(&[("OPENAI_API_KEY", "sk-o"), ("MISTRAL_API_KEY", "m")]);
        assert_eq!(
            resolve(None, &both).unwrap().api_key.as_deref(),
            Some("sk-o")
        );
        // Blank variables are unset.
        let blank = env_of(&[("OPENAI_API_KEY", " "), ("MISTRAL_API_KEY", "m")]);
        assert_eq!(resolve(None, blank).unwrap().api_key.as_deref(), Some("m"));
    }

    #[test]
    fn env_overrides_detection_and_file_overrides_env() {
        let env = env_of(&[
            ("OPENAI_API_KEY", "sk-o"),
            ("MISTRAL_API_KEY", "m"),
            ("BURROW_STT_URL", "https://api.mistral.ai/v1/"),
        ]);
        // The URL picks the provider, and with it the key and model.
        let p = resolve(None, &env).unwrap();
        assert_eq!(p.url, "https://api.mistral.ai/v1");
        assert_eq!(p.api_key.as_deref(), Some("m"));
        assert_eq!(p.model, "voxtral-mini-latest");

        let env = env_of(&[
            ("OPENAI_API_KEY", "sk-o"),
            ("BURROW_STT_URL", "https://stt.example/v1"),
            ("BURROW_STT_MODEL", "big"),
            ("BURROW_STT_API_KEY", "own"),
        ]);
        let p = resolve(None, &env).unwrap();
        assert_eq!(
            (p.url.as_str(), p.model.as_str(), p.api_key.as_deref()),
            ("https://stt.example/v1", "big", Some("own"))
        );
        assert_eq!(p.key_source, "key from env BURROW_STT_API_KEY");

        let f = file(|f| {
            f.url = Some("https://api.mistral.ai/v1".into());
            f.model = Some("voxtral-small-latest".into());
            f.api_key = Some("from-file".into());
        });
        let p = resolve(Some(&f), &env).unwrap();
        assert_eq!(
            (p.url.as_str(), p.model.as_str(), p.api_key.as_deref()),
            (
                "https://api.mistral.ai/v1",
                "voxtral-small-latest",
                Some("from-file")
            )
        );
        assert_eq!(p.key_source, "key from config.toml");
        // A bare key is for OpenAI.
        let p = resolve(None, env_of(&[("BURROW_STT_API_KEY", "k")])).unwrap();
        assert_eq!(p.url, "https://api.openai.com/v1");
    }

    #[test]
    fn named_keys_local_servers_and_switching_off() {
        let env = env_of(&[("OPENAI_API_KEY", "sk-o"), ("WORK_KEY", "w")]);
        let named = file(|f| f.api_key_env = Some("WORK_KEY".into()));
        let p = resolve(Some(&named), &env).unwrap();
        assert_eq!(p.api_key.as_deref(), Some("w"));
        assert_eq!(p.key_source, "key from env WORK_KEY");
        let missing = file(|f| f.api_key_env = Some("NOPE".into()));
        assert!(resolve(Some(&missing), &env).unwrap_err().contains("NOPE"));

        let off = file(|f| f.enabled = Some(false));
        assert_eq!(
            describe(&resolve(Some(&off), &env)),
            "off (disabled in config.toml)"
        );

        let local = file(|f| f.url = Some("http://127.0.0.1:8000/v1".into()));
        let p = resolve(Some(&local), env_of(&[])).unwrap();
        assert_eq!((p.api_key, p.model.as_str()), (None, GENERIC_MODEL));
        let remote = file(|f| f.url = Some("https://stt.example/v1".into()));
        assert!(resolve(Some(&remote), env_of(&[])).is_err());
        let bad = file(|f| f.url = Some("stt.example".into()));
        assert!(resolve(Some(&bad), &env).is_err());
    }

    #[test]
    fn a_named_providers_key_goes_to_that_provider() {
        let env = env_of(&[("OPENAI_API_KEY", "sk-o"), ("MISTRAL_API_KEY", "m")]);
        let named = file(|f| f.api_key_env = Some("MISTRAL_API_KEY".into()));
        let p = resolve(Some(&named), &env).unwrap();
        assert_eq!(
            (p.url.as_str(), p.model.as_str(), p.api_key.as_deref()),
            (
                "https://api.mistral.ai/v1",
                "voxtral-mini-latest",
                Some("m")
            )
        );
    }

    #[test]
    fn keys_never_go_over_plain_http_to_another_machine() {
        let env = env_of(&[("OPENAI_API_KEY", "sk-o")]);
        // A mistyped scheme would otherwise pick up OPENAI_API_KEY.
        let typo = file(|f| f.url = Some("http://api.openai.com/v1".into()));
        assert!(
            resolve(Some(&typo), &env)
                .unwrap_err()
                .contains("plain http")
        );
        let keyed = file(|f| {
            f.url = Some("http://stt.lan:8000/v1".into());
            f.api_key = Some("k".into());
        });
        assert!(resolve(Some(&keyed), &env).is_err());
        // Without a key, a server on the network is fine; on this machine a
        // key may go over http.
        let lan = file(|f| f.url = Some("http://stt.lan:8000/v1".into()));
        assert_eq!(resolve(Some(&lan), &env).unwrap().api_key, None);
        let local = file(|f| {
            f.url = Some("http://localhost:8000/v1".into());
            f.api_key = Some("k".into());
        });
        assert_eq!(
            resolve(Some(&local), &env).unwrap().api_key.as_deref(),
            Some("k")
        );
    }

    #[test]
    fn the_key_is_never_shown() {
        let p = resolve(None, env_of(&[("OPENAI_API_KEY", "sk-secret")]));
        assert!(!describe(&p).contains("sk-secret"));
        assert!(!format!("{p:?}").contains("sk-secret"));
        assert_eq!(
            describe(&p),
            "https://api.openai.com/v1 (model gpt-4o-mini-transcribe, key from env OPENAI_API_KEY)"
        );
        assert_eq!(
            describe(&resolve(None, env_of(&[]))),
            "off (no API key: set OPENAI_API_KEY or [dictation] in config.toml)"
        );
    }

    #[test]
    fn hosts() {
        assert_eq!(
            host("https://user:pw@api.openai.com:443/v1?x"),
            "api.openai.com"
        );
        assert_eq!(host("http://[::1]:8000/v1"), "::1");
        assert!(is_local("http://localhost:8000/v1"));
        assert!(is_local("http://[::1]/v1"));
        assert!(!is_local("https://localhost.example/v1"));
    }

    #[test]
    fn sniffs_formats() {
        let cases: [(&[u8], Option<Format>); 9] = [
            (b"RIFF\x24\0\0\0WAVEfmt ", Some(Format::Wav)),
            (b"OggS\0\x02\0\0\0\0\0\0", Some(Format::Ogg)),
            (b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81", Some(Format::Webm)),
            (b"\0\0\0\x20ftypM4A ", Some(Format::M4a)),
            (b"fLaC\0\0\0\x22", Some(Format::Flac)),
            (b"ID3\x04\0\0\0\0", Some(Format::Mp3)),
            (b"\xff\xfb\x90\x64", Some(Format::Mp3)),
            // AAC in ADTS: same sync bits, layer 00.
            (b"\xff\xf1\x50\x80", None),
            (b"RIFF\x24\0\0\0AVI ", None),
        ];
        for (head, want) in cases {
            assert_eq!(Format::sniff(head), want, "{head:?}");
        }
        assert_eq!(
            Format::from_mime("audio/webm;codecs=opus"),
            Some(Format::Webm)
        );
        assert_eq!(Format::from_mime(" Audio/X-WAV "), Some(Format::Wav));
        assert_eq!(Format::from_mime("audio/mp4"), Some(Format::M4a));
        assert_eq!(Format::from_mime("text/plain"), None);
    }

    fn b64(b: &[u8]) -> String {
        STANDARD.encode(b)
    }

    #[test]
    fn builds_the_form() {
        let wav = b"RIFF\x24\0\0\0WAVEfmt data";
        let body = form("B", &[("model", "m")], &b64(wav), None).unwrap();
        let mut want = b"--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n\
--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            .to_vec();
        want.extend_from_slice(wav);
        want.extend_from_slice(b"\r\n--B--\r\n");
        assert_eq!(body, want);
        // The MIME type wins over sniffing; a short recording sniffs whole.
        let body = form("B", &[], &b64(b"xyz"), Some("audio/ogg")).unwrap();
        assert!(String::from_utf8_lossy(&body).contains("filename=\"audio.ogg\""));
        assert_eq!(
            form("B", &[], &b64(b"ID3"), None).map(|b| b.len() > 3),
            Ok(true)
        );
    }

    #[test]
    fn refuses_bad_recordings() {
        let bad = |audio: &str, mime: Option<&str>| match form("B", &[], audio, mime) {
            Err(Failure::BadRequest(m)) => m,
            other => panic!("expected BadRequest, got {other:?}"),
        };
        assert!(bad("not base64!", Some("audio/wav")).contains("base64"));
        assert!(bad("not base64!", None).contains("base64"));
        assert!(bad(&b64(b"plain text, not audio"), None).contains("WAV"));
        assert!(bad("", Some("audio/wav")).contains("empty"));
        let huge = "A".repeat(MAX_AUDIO_BYTES.div_ceil(3) * 4 + 4);
        assert!(bad(&huge, Some("audio/wav")).contains("MiB"));
    }

    #[test]
    fn reads_provider_errors() {
        let openai =
            r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#;
        assert_eq!(
            error_message(openai).as_deref(),
            Some("Incorrect API key provided")
        );
        let mistral =
            r#"{"object":"error","message":"Unauthorized","type":"invalid_request_error"}"#;
        assert_eq!(error_message(mistral).as_deref(), Some("Unauthorized"));
        assert_eq!(
            error_message(r#"{"detail":"Not Found"}"#).as_deref(),
            Some("Not Found")
        );
        assert_eq!(error_message("<html>bad gateway</html>"), None);
    }
}
