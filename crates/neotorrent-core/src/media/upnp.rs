//! The bits of XML and SOAP that UPnP/DLNA runs on. Hand-rolled: the
//! documents are tiny and regular, and devices are sloppy enough about
//! namespaces that matching on local names is what works anyway.

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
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

pub fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The content of the first element with local name `name` at or after the
/// start of `xml`, and the text following that element.
fn next_element<'a>(xml: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let mut at = 0;
    while let Some(open) = xml[at..].find('<') {
        let tag_start = at + open + 1;
        let rest = &xml[tag_start..];
        let tag_len = rest.find(|c: char| c.is_whitespace() || c == '>' || c == '/')?;
        let tag = &rest[..tag_len];
        at = tag_start;
        if tag.is_empty() || tag.rsplit(':').next() != Some(name) {
            continue;
        }
        let open_end = tag_start + rest.find('>')?;
        if xml[..open_end].ends_with('/') {
            return Some(("", &xml[open_end + 1..]));
        }
        let content = &xml[open_end + 1..];
        let close = format!("</{tag}>");
        let end = content.find(&close)?;
        return Some((&content[..end], &content[end + close.len()..]));
    }
    None
}

/// Content of the first element named `name`, whatever its namespace prefix.
pub fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    next_element(xml, name).map(|(content, _)| content.trim())
}

/// Content of every (non-nested) element named `name`.
pub fn elements<'a>(mut xml: &'a str, name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    while let Some((content, rest)) = next_element(xml, name) {
        out.push(content);
        xml = rest;
    }
    out
}

fn soap(body: String) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>{body}</s:Body></s:Envelope>"
    )
}

fn arguments(args: &[(&str, &str)]) -> String {
    args.iter()
        .map(|(name, value)| format!("<{name}>{}</{name}>", escape(value)))
        .collect()
}

/// A SOAP request invoking `action` of `service`.
pub fn request(service: &str, action: &str, args: &[(&str, &str)]) -> String {
    soap(format!(
        "<u:{action} xmlns:u=\"{service}\">{}</u:{action}>",
        arguments(args)
    ))
}

/// The SOAP reply to `action` of `service`.
pub fn response(service: &str, action: &str, args: &[(&str, &str)]) -> String {
    soap(format!(
        "<u:{action}Response xmlns:u=\"{service}\">{}</u:{action}Response>",
        arguments(args)
    ))
}

pub fn fault(code: u32, description: &str) -> String {
    soap(format!(
        "<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>\
         <detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">\
         <errorCode>{code}</errorCode><errorDescription>{description}</errorDescription>\
         </UPnPError></detail></s:Fault>"
    ))
}

/// `H:MM:SS`, as AVTransport wants positions.
pub fn clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
}

/// Seconds from `H:MM:SS[.fff]`; `None` for placeholders like `NOT_IMPLEMENTED`.
pub fn parse_clock(text: &str) -> Option<f64> {
    let mut seconds = 0.0;
    for part in text.trim().split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_round_trips() {
        let text = "Tom & \"Jerry\" <1940's>";
        assert_eq!(
            escape(text),
            "Tom &amp; &quot;Jerry&quot; &lt;1940&apos;s&gt;"
        );
        assert_eq!(unescape(&escape(text)), text);
    }

    #[test]
    fn elements_match_on_local_name() {
        let xml = "<root xmlns:u=\"x\"><u:name a=\"1\"> Living Room </u:name>\
                   <service><type>A</type></service><empty/><service><type>B</type></service></root>";
        assert_eq!(element(xml, "name"), Some("Living Room"));
        assert_eq!(element(xml, "empty"), Some(""));
        assert_eq!(element(xml, "missing"), None);
        let services = elements(xml, "service");
        assert_eq!(services.len(), 2);
        assert_eq!(element(services[1], "type"), Some("B"));
    }

    #[test]
    fn requests_escape_their_arguments() {
        let xml = request(
            "urn:x:service:AVTransport:1",
            "Play",
            &[("Speed", "1"), ("X", "<a>")],
        );
        assert!(xml.contains("<u:Play xmlns:u=\"urn:x:service:AVTransport:1\"><Speed>1</Speed>"));
        assert_eq!(element(&xml, "X"), Some("&lt;a&gt;"));
    }

    #[test]
    fn clocks() {
        assert_eq!(clock(3725.9), "1:02:05");
        assert_eq!(parse_clock("1:02:05"), Some(3725.0));
        assert_eq!(parse_clock("0:00:07.500"), Some(7.5));
        assert_eq!(parse_clock("NOT_IMPLEMENTED"), None);
    }
}
