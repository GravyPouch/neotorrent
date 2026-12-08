//! Playing on a DLNA renderer (a TV, console, receiver…): find it, hand it a
//! URL to fetch, and drive its transport.

use std::net::IpAddr;
use std::time::Duration;

use super::{ssdp, upnp};

const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renderer {
    pub name: String,
    /// URL of the device description; identifies the renderer.
    pub location: String,
    /// The AVTransport service's exact type (devices implement :1, :2 or :3).
    service: String,
    control_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportState {
    Playing,
    Paused,
    Stopped,
    /// Buffering, or between states.
    Loading,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub state: TransportState,
    pub position: f64,
    /// 0 when the renderer doesn't know.
    pub duration: f64,
}

/// Pick the renderer out of a device description fetched from `location`.
fn parse_description(xml: &str, location: &str) -> Option<Renderer> {
    let service = upnp::elements(xml, "service")
        .into_iter()
        .find(|s| upnp::element(s, "serviceType").is_some_and(|t| t.contains(":AVTransport:")))?;
    let base = upnp::element(xml, "URLBase")
        .filter(|b| !b.is_empty())
        .unwrap_or(location);
    let control = upnp::unescape(upnp::element(service, "controlURL")?);
    let control_url = url::Url::parse(base).ok()?.join(&control).ok()?;
    Some(Renderer {
        name: upnp::unescape(upnp::element(xml, "friendlyName").unwrap_or("DLNA device")),
        location: location.to_string(),
        service: upnp::element(service, "serviceType")?.to_string(),
        control_url: control_url.into(),
    })
}

pub async fn describe(client: &reqwest::Client, location: &str) -> Result<Renderer, String> {
    let xml = client
        .get(location)
        .send()
        .await
        .map_err(|e| format!("device unreachable: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    parse_description(&xml, location).ok_or_else(|| "not a media renderer".into())
}

/// Renderers on the local network that answer within `wait`.
pub async fn discover(client: &reqwest::Client, lan: IpAddr, wait: Duration) -> Vec<Renderer> {
    let locations = ssdp::search(lan, AV_TRANSPORT, wait).await;
    let mut tasks = Vec::new();
    for location in locations {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            describe(&client, &location).await.ok()
        }));
    }
    let mut renderers = Vec::new();
    for task in tasks {
        if let Ok(Some(renderer)) = task.await {
            renderers.push(renderer);
        }
    }
    renderers.sort_by(|a, b| a.name.cmp(&b.name));
    renderers
}

/// What a renderer needs to know about a stream before fetching it.
pub struct Media<'a> {
    pub url: &'a str,
    pub title: &'a str,
    pub mime: &'a str,
    pub audio: bool,
    /// The DLNA "fourth field" of the protocol info.
    pub features: &'a str,
}

fn didl(media: &Media) -> String {
    let class = if media.audio {
        "object.item.audioItem.musicTrack"
    } else {
        "object.item.videoItem"
    };
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\"><dc:title>{}</dc:title>\
         <upnp:class>{class}</upnp:class>\
         <res protocolInfo=\"http-get:*:{}:{}\">{}</res></item></DIDL-Lite>",
        upnp::escape(media.title),
        media.mime,
        media.features,
        upnp::escape(media.url),
    )
}

impl Renderer {
    async fn invoke(
        &self,
        client: &reqwest::Client,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<String, String> {
        let mut all = vec![("InstanceID", "0")];
        all.extend_from_slice(args);
        let reply = client
            .post(&self.control_url)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", format!("\"{}#{action}\"", self.service))
            .body(upnp::request(&self.service, action, &all))
            .send()
            .await
            .map_err(|e| format!("{} isn't responding: {e}", self.name))?;
        let ok = reply.status().is_success();
        let body = reply.text().await.map_err(|e| e.to_string())?;
        if ok {
            return Ok(body);
        }
        let detail = upnp::element(&body, "errorDescription")
            .filter(|d| !d.is_empty())
            .or(upnp::element(&body, "errorCode"))
            .unwrap_or("request refused");
        Err(format!("{} refused to {action}: {detail}", self.name))
    }

    /// Load `media` and start playing it.
    pub async fn play_media(
        &self,
        client: &reqwest::Client,
        media: &Media<'_>,
    ) -> Result<(), String> {
        // Renderers reject a new URI while the previous one is still playing.
        let _ = self.invoke(client, "Stop", &[]).await;
        let metadata = didl(media);
        let args = [
            ("CurrentURI", media.url),
            ("CurrentURIMetaData", metadata.as_str()),
        ];
        self.invoke(client, "SetAVTransportURI", &args).await?;
        self.play(client).await
    }

    pub async fn play(&self, client: &reqwest::Client) -> Result<(), String> {
        self.invoke(client, "Play", &[("Speed", "1")])
            .await
            .map(drop)
    }

    pub async fn pause(&self, client: &reqwest::Client) -> Result<(), String> {
        self.invoke(client, "Pause", &[]).await.map(drop)
    }

    pub async fn stop(&self, client: &reqwest::Client) -> Result<(), String> {
        self.invoke(client, "Stop", &[]).await.map(drop)
    }

    pub async fn seek(&self, client: &reqwest::Client, seconds: f64) -> Result<(), String> {
        let target = upnp::clock(seconds);
        let args = [("Unit", "REL_TIME"), ("Target", target.as_str())];
        self.invoke(client, "Seek", &args).await.map(drop)
    }

    pub async fn status(&self, client: &reqwest::Client) -> Result<Status, String> {
        let transport = self.invoke(client, "GetTransportInfo", &[]).await?;
        let position = self.invoke(client, "GetPositionInfo", &[]).await?;
        let state = match upnp::element(&transport, "CurrentTransportState") {
            Some("PLAYING") => TransportState::Playing,
            Some("PAUSED_PLAYBACK") => TransportState::Paused,
            Some("STOPPED" | "NO_MEDIA_PRESENT") => TransportState::Stopped,
            _ => TransportState::Loading,
        };
        let time = |name| {
            upnp::element(&position, name)
                .and_then(upnp::parse_clock)
                .unwrap_or(0.0)
        };
        Ok(Status {
            state,
            position: time("RelTime"),
            duration: time("TrackDuration"),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const DESCRIPTION: &str = r#"<?xml version="1.0"?>
        <root xmlns="urn:schemas-upnp-org:device-1-0"><device>
        <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
        <friendlyName>Living Room TV &amp; Soundbar</friendlyName>
        <serviceList>
          <service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
            <controlURL>/rc/control</controlURL></service>
          <service><serviceType>urn:schemas-upnp-org:service:AVTransport:2</serviceType>
            <controlURL>/avt/control?a=1&amp;b=2</controlURL></service>
        </serviceList></device></root>"#;

    #[test]
    fn finds_the_transport_service() {
        let r = parse_description(DESCRIPTION, "http://10.0.0.9:9197/dmr").unwrap();
        assert_eq!(r.name, "Living Room TV & Soundbar");
        assert_eq!(r.service, "urn:schemas-upnp-org:service:AVTransport:2");
        assert_eq!(r.control_url, "http://10.0.0.9:9197/avt/control?a=1&b=2");
    }

    #[test]
    fn url_base_and_non_renderers() {
        let xml = DESCRIPTION.replace(
            "<device>",
            "<URLBase>http://10.0.0.9:1234/</URLBase><device>",
        );
        let r = parse_description(&xml, "http://10.0.0.9:9197/dmr").unwrap();
        assert!(r
            .control_url
            .starts_with("http://10.0.0.9:1234/avt/control"));
        let server = DESCRIPTION.replace("AVTransport", "ContentDirectory");
        assert_eq!(parse_description(&server, "http://10.0.0.9/"), None);
    }

    #[test]
    fn metadata_describes_the_stream() {
        let xml = didl(&Media {
            url: "http://10.0.0.2:5000/t/file/media.mkv?a=1&b=2",
            title: "Big <Buck> Bunny",
            mime: "video/x-matroska",
            audio: false,
            features: "DLNA.ORG_OP=01",
        });
        assert_eq!(upnp::element(&xml, "title"), Some("Big &lt;Buck&gt; Bunny"));
        assert_eq!(upnp::element(&xml, "class"), Some("object.item.videoItem"));
        assert!(xml.contains("protocolInfo=\"http-get:*:video/x-matroska:DLNA.ORG_OP=01\""));
        assert!(xml.contains(">http://10.0.0.2:5000/t/file/media.mkv?a=1&amp;b=2</res>"));
    }
}
