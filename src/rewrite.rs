use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};

/// Prepares an incoming provider email for Resend Broadcasts:
/// - removes provider (Acelle-style) open/click tracking pixels
/// - unwraps provider click-tracking URLs back to the real destination URL
///
/// Resend then applies its own open pixel and click tracking to the clean HTML.
pub fn prepare_content(html: &str, text: &str) -> (String, String) {
    let html = strip_tracking_pixels(html);
    let html = rewrite_links(&html, true);
    let text = rewrite_links(text, false);
    (html, text)
}

fn strip_tracking_pixels(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;
    let mut search = 0usize;

    while let Some(rel) = lower[search..].find("<img") {
        let start = search + rel;
        let Some(close_rel) = lower[start..].find('>') else {
            break;
        };
        let end = start + close_rel + 1;
        let tag = &html[start..end];
        if is_tracking_pixel(tag) {
            out.push_str(&html[cursor..start]);
            cursor = end;
        }
        search = end;
    }
    out.push_str(&html[cursor..]);
    out
}

fn is_tracking_pixel(tag: &str) -> bool {
    let Some(src) = attr_value(tag, "src") else {
        return false;
    };
    if is_acelle_open_pixel(&src) {
        return true;
    }
    let src_lower = src.to_ascii_lowercase();
    if src_lower.contains("/images/transparent.gif") || src_lower.ends_with("transparent.gif") {
        let tag_lower = tag.to_ascii_lowercase();
        if tag_lower.contains("width=\"0\"")
            || tag_lower.contains("width='0'")
            || tag_lower.contains("height=\"0\"")
            || tag_lower.contains("height='0'")
            || tag_lower.contains("visibility:hidden")
            || tag_lower.contains("display:none")
            || tag_lower.contains("x-client-message-id")
        {
            return true;
        }
    }
    false
}

fn is_acelle_open_pixel(src: &str) -> bool {
    let Some(mut segments) = url_segments(src) else {
        return false;
    };
    while segments.last() == Some(&"") {
        segments.pop();
    }
    let len = segments.len();
    len >= 3
        && segments[len - 1] == "open"
        && segments[len - 3] == "p"
        && !segments[len - 2].is_empty()
}

fn rewrite_links(input: &str, html: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut index = 0usize;

    while index < input.len() {
        let rest = &input[index..];
        let scheme_len = if rest.starts_with("https://") {
            Some(5)
        } else if rest.starts_with("http://") {
            Some(4)
        } else {
            None
        };
        let Some(scheme_len) = scheme_len else {
            index += rest.chars().next().map(char::len_utf8).unwrap_or(1);
            continue;
        };

        if index > 0 {
            let prev = input[..index].chars().next_back().unwrap();
            if prev.is_ascii_alphanumeric() || matches!(prev, ':' | '/' | '_' | '-') {
                index += scheme_len;
                continue;
            }
        }

        let mut end = input.len();
        for (offset, ch) in rest.char_indices() {
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | ')' | ']' | '(' | '`') {
                end = index + offset;
                break;
            }
        }
        let candidate = &input[index..end];
        if let Some(destination) = decode_acelle_click(candidate) {
            out.push_str(&input[cursor..index]);
            if html {
                out.push_str(&escape_html_url(&destination));
            } else {
                out.push_str(&destination);
            }
            cursor = end;
        }
        index = end;
    }

    out.push_str(&input[cursor..]);
    out
}

fn decode_acelle_click(url: &str) -> Option<String> {
    let segments = url_segments(url)?;
    for window in segments.windows(4) {
        if window[0] == "p"
            && window[2] == "click"
            && !window[1].is_empty()
            && !window[3].is_empty()
        {
            if let Some(destination) = decode_destination(window[1]) {
                return Some(destination);
            }
        }
    }
    None
}

fn decode_destination(encoded: &str) -> Option<String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .or_else(|_| URL_SAFE.decode(encoded))
        .ok()?;
    let destination = String::from_utf8(bytes).ok()?;
    (destination.starts_with("https://") || destination.starts_with("http://"))
        .then_some(destination)
}

fn url_segments(url: &str) -> Option<Vec<&str>> {
    let clean = url.split(['?', '#']).next()?;
    let (_, rest) = clean.split_once("://")?;
    let (_, path) = rest.split_once('/')?;
    Some(path.split('/').collect())
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0usize;
    while let Some(rel) = lower[index..].find(name) {
        let pos = index + rel;
        index = pos + name.len();
        let prev_ok = pos == 0 || bytes[pos - 1].is_ascii_whitespace();
        let mut cursor = pos + name.len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if !prev_ok || cursor >= bytes.len() || bytes[cursor] != b'=' {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return None;
        }
        let quote = bytes[cursor];
        if quote == b'"' || quote == b'\'' {
            let start = cursor + 1;
            let end = lower[start..].find(quote as char)? + start;
            return Some(tag[start..end].to_string());
        }
        let end = lower[cursor..]
            .find(|ch: char| ch.is_whitespace() || ch == '>')
            .map(|offset| cursor + offset)
            .unwrap_or(tag.len());
        return Some(tag[cursor..end].to_string());
    }
    None
}

fn escape_html_url(url: &str) -> String {
    url.replace("&amp;", "&")
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLICK_ONE: &str = "https://app.fgmediallc.com/p/aHR0cHM6Ly93d3cueW91dHViZS5jb20vd2F0Y2g_dj0tNFdoYkV0dGcybw/click/dGVzdC10b2tlbg";
    const CLICK_TWO: &str = "https://app.fgmediallc.com/p/aHR0cHM6Ly93d3cueW91dHViZS5jb20vd2F0Y2g_dj1oQ1cyTkhiV053QQ/click/dGVzdC10b2tlbg";
    const OPEN_PIXEL: &str = "https://app.fgmediallc.com/p/dGVzdC10b2tlbg/open";
    const TRANSPARENT_PIXEL: &str = "https://app.fgmediallc.com/images/transparent.gif";
    const UNSUBSCRIBE: &str = "https://app.fgmediallc.com/c/6/unsubscribe/dGVzdC10b2tlbg";

    #[test]
    fn decodes_acelle_click_urls() {
        assert_eq!(
            decode_acelle_click(CLICK_ONE).as_deref(),
            Some("https://www.youtube.com/watch?v=-4WhbEttg2o")
        );
        assert_eq!(
            decode_acelle_click(CLICK_TWO).as_deref(),
            Some("https://www.youtube.com/watch?v=hCW2NHbWNwA")
        );
        assert_eq!(decode_acelle_click(OPEN_PIXEL), None);
        assert_eq!(decode_acelle_click(UNSUBSCRIBE), None);
        assert_eq!(
            decode_acelle_click("https://example.com/p/aHR0cHM6Ly9leGFtcGxlLmNvbS9h?x=1"),
            None
        );
    }

    #[test]
    fn strips_acelle_pixels_and_unwraps_click_links() {
        let html = format!(
            r##"<html><body>
            <p><a href="{CLICK_ONE}" style="color:#1a73e8">Click here to watch</a></p>
            <p><a href="{UNSUBSCRIBE}">Unsubscribe</a></p>
            <img alt="This is a tracking pixel" src="{OPEN_PIXEL}" width="0" height="0" style="visibility:hidden">
            <img src="{TRANSPARENT_PIXEL}" data="X-Client-Message-Id: 1798308930448420.6b3004423091f.6b1bd40401aef@gmail.com" alt="X-Client-Message-Id: 1798308930448420.6b3004423091f.6b1bd40401aef@gmail.com" width="0" height="0" style="visibility:hidden">
            <img src="https://img.youtube.com/vi/-4WhbEttg2o/hqdefault.jpg" alt="thumb">
            </body></html>"##
        );
        let text = format!("[Click here to watch]({CLICK_ONE})\n\nUnsubscribe: {UNSUBSCRIBE}\n");

        let (html, text) = prepare_content(&html, &text);

        assert!(html.contains(r#"href="https://www.youtube.com/watch?v=-4WhbEttg2o""#));
        assert!(!html.contains("app.fgmediallc.com/p/"));
        assert!(!html.contains("/open"));
        assert!(!html.contains("transparent.gif"));
        assert!(!html.contains("X-Client-Message-Id"));
        assert!(html.contains("https://img.youtube.com/vi/-4WhbEttg2o/hqdefault.jpg"));
        assert!(html.contains(UNSUBSCRIBE), "unsubscribe link must be kept");

        assert!(text.contains("[Click here to watch](https://www.youtube.com/watch?v=-4WhbEttg2o)"));
        assert!(!text.contains("app.fgmediallc.com/p/"));
        assert!(text.contains(UNSUBSCRIBE));
    }

    #[test]
    fn leaves_normal_content_untouched() {
        let html = r#"<p>Hello <a href="https://example.com/a?b=1&amp;c=2">x</a></p>"#;
        let (out_html, out_text) = prepare_content(html, "Hello");
        assert_eq!(out_html, html);
        assert_eq!(out_text, "Hello");
    }
}
