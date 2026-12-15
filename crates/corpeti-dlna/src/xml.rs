//! Just enough XML for UPnP device descriptions and SOAP responses.
//!
//! UPnP documents are small and flat, so tags are found by local name (any
//! namespace prefix) instead of pulling in a full parser.

/// Escapes text for an XML element or attribute value.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Reverses [`escape`] plus numeric character references.
pub fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Finds the next element named `local` (with or without a namespace prefix) and
/// returns (inner text start, inner text end, index just past the closing tag).
fn find_element(xml: &str, local: &str, from: usize) -> Option<(usize, usize, usize)> {
    let bytes = xml.as_bytes();
    let mut i = from;
    while let Some(off) = xml[i..].find('<') {
        let start = i + off;
        let name_start = start + 1;
        let name_end = xml[name_start..]
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .map(|e| name_start + e)?;
        let name = &xml[name_start..name_end];
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if local_name == local
            && !name.starts_with('/')
            && !name.starts_with('?')
            && !name.starts_with('!')
        {
            let open_end = xml[name_end..].find('>').map(|e| name_end + e)?;
            if bytes[open_end - 1] == b'/' {
                return Some((open_end + 1, open_end + 1, open_end + 1));
            }
            let close = format!("</{name}>");
            let close_at = xml[open_end + 1..].find(&close).map(|e| open_end + 1 + e)?;
            return Some((open_end + 1, close_at, close_at + close.len()));
        }
        i = name_start;
        if i >= xml.len() {
            break;
        }
    }
    None
}

/// Text of the first element named `local`, unescaped and trimmed.
pub fn text(xml: &str, local: &str) -> Option<String> {
    find_element(xml, local, 0).map(|(s, e, _)| unescape(xml[s..e].trim()))
}

/// Inner XML of every element named `local`, in document order (not nested in each other).
pub fn blocks<'a>(xml: &'a str, local: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some((s, e, next)) = find_element(xml, local, from) {
        out.push(&xml[s..e]);
        from = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_round_trips() {
        let s = "Tom & Jerry <\"S01\"> 'ep'";
        assert_eq!(unescape(&escape(s)), s);
        assert_eq!(unescape("a&#38;b&#x3C;c&bogus;"), "a&b<c&bogus;");
    }

    #[test]
    fn finds_tags_with_any_prefix() {
        let xml = r#"<?xml version="1.0"?><root xmlns="urn:x"><device><friendlyName>[LG] TV &amp; co</friendlyName>
            <serviceList><service><serviceType>urn:a:1</serviceType><controlURL>/a</controlURL></service>
            <service><serviceType>urn:b:1</serviceType><controlURL>/b</controlURL><empty/></service></serviceList></device></root>"#;
        assert_eq!(text(xml, "friendlyName").as_deref(), Some("[LG] TV & co"));
        let svcs = blocks(xml, "service");
        assert_eq!(svcs.len(), 2);
        assert_eq!(text(svcs[1], "controlURL").as_deref(), Some("/b"));
        assert_eq!(text(svcs[1], "empty").as_deref(), Some(""));
        let soap = "<s:Envelope><s:Body><u:GetPositionInfoResponse><RelTime>0:01:02</RelTime></u:GetPositionInfoResponse></s:Body></s:Envelope>";
        assert_eq!(text(soap, "RelTime").as_deref(), Some("0:01:02"));
        assert!(blocks(soap, "serviceList").is_empty());
    }
}
