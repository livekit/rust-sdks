// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Credential masking for log lines that leave the device.

/// `body` with credentials replaced: the value after `Bearer`, or after a `token` key (`token=`,
/// `access_token=`, `"token": "…"`, quoted or not, any spacing), becomes `<redacted>`, and every
/// compact JWT becomes `<jwt>`, whatever the punctuation around it. A participant token quoted
/// in an error must not leave the device.
///
/// A compact JWT here is three base64url segments whose header and payload each decode to bytes
/// that start with `{`, after optional whitespace. The check reads only that prefix and does not
/// parse the JSON. Text that is no JWT but has this shape is therefore masked too.
pub fn mask_credentials(body: &str) -> String {
    let body = mask_credential_values(body);
    let jwt_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut out = String::with_capacity(body.len());
    let mut rest = body.as_str();
    while let Some(start) = rest.find(jwt_char) {
        out.push_str(&rest[..start]);
        let run = &rest[start..];
        let run = &run[..run.find(|c| !jwt_char(c)).unwrap_or(run.len())];
        mask_run(run, &mut out);
        rest = &rest[start + run.len()..];
    }
    out.push_str(rest);
    out
}

/// Push `run` (base64url characters and dots) with every `header.payload.signature` inside it —
/// the signature may be empty, dots or a word glued on with `-`/`_` may surround it — as `<jwt>`.
fn mask_run(run: &str, out: &mut String) {
    let segments: Vec<&str> = run.split('.').collect();
    let mut i = 0;
    while i < segments.len() {
        if i > 0 {
            out.push('.');
        }
        let token = segments.get(i + 2).and_then(|_| {
            json_object(segments[i + 1]).then_some(())?;
            header_start(segments[i])
        });
        let Some(at) = token else {
            out.push_str(segments[i]);
            i += 1;
            continue;
        };
        out.push_str(&segments[i][..at]);
        out.push_str("<jwt>");
        i += 3;
    }
}

/// Where a JWT header starts in `segment`: at its start, or after a `-`/`_` joining a word to it.
fn header_start(segment: &str) -> Option<usize> {
    std::iter::once(0)
        .chain(segment.match_indices(['-', '_']).map(|(i, _)| i + 1))
        .find(|&at| json_object(&segment[at..]))
}

/// A base64url segment whose decoded bytes start, after whitespace, with `{`.
fn json_object(segment: &str) -> bool {
    let sextet = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'-' => 62,
        _ => 63, // `_`: the caller only passes base64url characters
    };
    let (mut acc, mut bits) = (0u32, 0);
    for c in segment.bytes() {
        // Keep the 12 bits that can still hold an undecoded byte.
        acc = (acc << 6 | u32::from(sextet(c))) & 0xFFF;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let byte = (acc >> bits) as u8;
            if !byte.is_ascii_whitespace() {
                return byte == b'{';
            }
        }
    }
    false
}

/// The value after a credential marker (matched case-insensitively) as `<redacted>`: after
/// `bearer` and whitespace, or after `bearer`/`token`, an optional closing quote, `=` or `:`, with any
/// whitespace and an optional opening quote in between. A quoted value ends at its closing quote,
/// any other at a delimiter. One pass over `body`: a marker is looked for at each byte, never by
/// searching the rest of the text for every marker again, so a body full of one marker and
/// none of the other (`token expired`, over and over) costs the same as any other.
fn mask_credential_values(body: &str) -> String {
    // Same byte offsets as `body`: ASCII lowercasing never changes a length.
    let lower = body.to_ascii_lowercase();
    let lower = lower.as_bytes();
    let mut out = String::with_capacity(body.len());
    let (mut at, mut from) = (0, 0);
    while from < lower.len() {
        let rest = &lower[from..];
        let len = if rest.starts_with(b"bearer") {
            "bearer".len()
        } else if rest.starts_with(b"token") {
            "token".len()
        } else {
            from += 1;
            continue;
        };
        // Right after an ASCII marker: a char boundary of `body` as well.
        from += len;
        let Some(value) = credential_value(&body[from..], len == "bearer".len()) else { continue };
        let (start, end) = (from + value.start, from + value.end);
        out.push_str(&body[at..start]);
        out.push_str("<redacted>");
        at = end;
        from = end;
    }
    out.push_str(&body[at..]);
    out
}

/// The non-empty value in `rest`, which follows a `bearer` (`bearer`) or `token` key, as a byte
/// range. Only a bearer value may follow its key after whitespace alone: `token expired` is prose.
fn credential_value(rest: &str, bearer: bool) -> Option<std::ops::Range<usize>> {
    let trimmed = |s: &str| s.len() - s.trim_start().len();
    let skip = if bearer && rest.starts_with(char::is_whitespace) {
        trimmed(rest)
    } else {
        let quote = usize::from(rest.starts_with(['"', '\'']));
        let after = &rest[quote..];
        let gap = trimmed(after);
        if !after[gap..].starts_with(['=', ':']) {
            return None;
        }
        quote + gap + 1 + trimmed(&after[gap + 1..])
    };
    let value = &rest[skip..];
    let (start, len) = match value.chars().next() {
        Some(q @ ('"' | '\'')) => (skip + 1, value[1..].find(q).unwrap_or(value.len() - 1)),
        _ => (
            skip,
            value
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';' | ')' | '<' | '>')
                })
                .unwrap_or(value.len()),
        ),
    };
    (len > 0).then_some(start..start + len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LogRecord, LogSource, Severity};

    #[test]
    fn a_core_line_is_masked_and_names_its_call_site() {
        let line = LogRecord::core(
            Severity::Error,
            "livekit::rtc_engine",
            Some("engine.rs"),
            Some(7),
            format_args!("connect failed: wss://x/rtc?access_token={}&auto=1", "secret"),
        );
        assert_eq!(line.body, "connect failed: wss://x/rtc?access_token=<redacted>&auto=1");
        assert_eq!((line.severity, line.source), (Severity::Error, LogSource::Ffi));
        assert_eq!(line.logger.as_deref(), Some("livekit::rtc_engine"));
        assert_eq!((line.file.as_deref(), line.line), (Some("engine.rs"), Some(7)));
        assert_eq!((line.function, line.span_id), (None, None));
    }

    #[test]
    fn credentials_are_masked_and_prose_is_kept() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJib2IifQ.c2lnbmF0dXJl-_x";
        // A valid token need not start `eyJ`: a header `{ "alg":…` and a payload with leading
        // whitespace encode differently.
        let spaced = "eyAiYWxnIjoiSFMyNTYiLCJ0eXAiOiJKV1QifQ\
                      .CiAgeyJzdWIiOiJib2IiLCJ2aWRlbyI6eyJyb29tIjoiciJ9fQ.c2lnbmF0dXJlLWJ5dGVz";
        assert_eq!(mask_credentials(r#"{"token":"abc.def"}"#), r#"{"token":"<redacted>"}"#);
        // A JWT inside a punctuation-delimited run, and credential values that are quoted or
        // spaced.
        for (logged, masked) in [
            (format!("token (...{jwt})"), "token (...<jwt>)".to_owned()),
            (format!("token (...{spaced})"), "token (...<jwt>)".to_owned()),
            (format!("id=lk_{jwt}.x"), "id=lk_<jwt>.x".to_owned()),
            (r#"token="opaque-secret""#.into(), r#"token="<redacted>""#.into()),
            (r#"{"token": "opaque-secret"}"#.into(), r#"{"token": "<redacted>"}"#.into()),
            (
                r#"{"token" : 'opaque secret', "k": 1}"#.into(),
                r#"{"token" : '<redacted>', "k": 1}"#.into(),
            ),
            (
                "Authorization: Bearer  opaque-secret".into(),
                "Authorization: Bearer  <redacted>".into(),
            ),
            ("ACCESS_TOKEN = opaque-secret&x".into(), "ACCESS_TOKEN = <redacted>&x".into()),
        ] {
            assert_eq!(mask_credentials(&logged), masked, "{logged}");
        }
        let unsigned = "eyAiYWxnIjoiSFMyNTYiLCJ0eXAiOiJKV1QifQ.CiAgeyJzdWIiOiJib2IifQ.";
        assert_eq!(mask_credentials(unsigned), "<jwt>", "an unsigned token is masked too");
        for kept in [
            "eyJ",
            "eyJabc.",
            "eyJabc..sig",
            "see eyJ-not-a-token.",
            "plain",
            "wss://p.livekit.cloud/rtc",
            "v1.2.3 of livekit_api.client.rs",
            "token expired, tokens: 3, token_type=x",
            "(...eyJ)",
        ] {
            assert_eq!(mask_credentials(kept), kept);
        }
    }

    /// Masking is one pass over the body: 1.2 MB of one marker and none of the other, which once
    /// searched the rest of the text again at every occurrence (seconds), costs milliseconds.
    #[test]
    fn masking_a_body_full_of_one_marker_is_linear() {
        let body = "token expired ".repeat(90_000);
        let started = std::time::Instant::now();
        assert_eq!(mask_credentials(&body), body, "prose is kept");
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "{took:?} for {} bytes", body.len());
        let body = "Bearer x ".repeat(100_000);
        assert_eq!(mask_credentials(&body), "Bearer <redacted> ".repeat(100_000));
    }
}
