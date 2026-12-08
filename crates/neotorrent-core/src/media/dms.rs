//! The documents of a minimal DLNA media server: a device description and a
//! ContentDirectory that lists every playable file as one flat folder.

use super::upnp;

pub const CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub const CONNECTION_MANAGER: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";

/// DLNA flags for a file served with byte ranges…
pub const FILE_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
/// …and for a stream converted on the fly, seekable by time only.
pub const TRANSCODE_FEATURES: &str =
    "DLNA.ORG_OP=10;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000";
pub const TRANSCODE_MIME: &str = "video/mpeg";

/// One entry of the content directory.
pub struct Entry {
    pub id: String,
    pub title: String,
    pub audio: bool,
    pub size: u64,
    pub mime: &'static str,
    pub url: String,
    /// A transport-stream rendition for renderers that can't play the file.
    pub transcode_url: Option<String>,
}

pub fn device(uuid: &str, name: &str) -> String {
    let service = |kind: &str, short: &str| {
        format!(
            "<service><serviceType>urn:schemas-upnp-org:service:{kind}:1</serviceType>\
             <serviceId>urn:upnp-org:serviceId:{kind}</serviceId>\
             <SCPDURL>/dlna/{short}.xml</SCPDURL>\
             <controlURL>/dlna/control/{short}</controlURL>\
             <eventSubURL>/dlna/event/{short}</eventSubURL></service>"
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <root xmlns=\"urn:schemas-upnp-org:device-1-0\" xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion><device>\
         <deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>\
         <friendlyName>{}</friendlyName>\
         <manufacturer>NeoTorrent</manufacturer>\
         <modelName>NeoTorrent</modelName><modelNumber>1</modelNumber>\
         <UDN>uuid:{uuid}</UDN>\
         <dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>\
         <serviceList>{}{}</serviceList></device></root>",
        upnp::escape(name),
        service("ContentDirectory", "cds"),
        service("ConnectionManager", "cm"),
    )
}

/// (name, is input, related state variable)
type Argument<'a> = (&'a str, bool, &'a str);
/// (name, arguments)
type Action<'a> = (&'a str, &'a [Argument<'a>]);

fn scpd(actions: &[Action], variables: &[(&str, &str)]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion><actionList>",
    );
    for (name, args) in actions {
        out.push_str(&format!("<action><name>{name}</name><argumentList>"));
        for (arg, input, variable) in *args {
            let direction = if *input { "in" } else { "out" };
            out.push_str(&format!(
                "<argument><name>{arg}</name><direction>{direction}</direction>\
                 <relatedStateVariable>{variable}</relatedStateVariable></argument>"
            ));
        }
        out.push_str("</argumentList></action>");
    }
    out.push_str("</actionList><serviceStateTable>");
    for (name, kind) in variables {
        out.push_str(&format!(
            "<stateVariable sendEvents=\"no\"><name>{name}</name><dataType>{kind}</dataType></stateVariable>"
        ));
    }
    out.push_str("</serviceStateTable></scpd>");
    out
}

pub fn content_directory_scpd() -> String {
    scpd(
        &[
            (
                "Browse",
                &[
                    ("ObjectID", true, "A_ARG_TYPE_ObjectID"),
                    ("BrowseFlag", true, "A_ARG_TYPE_BrowseFlag"),
                    ("Filter", true, "A_ARG_TYPE_Filter"),
                    ("StartingIndex", true, "A_ARG_TYPE_Index"),
                    ("RequestedCount", true, "A_ARG_TYPE_Count"),
                    ("SortCriteria", true, "A_ARG_TYPE_SortCriteria"),
                    ("Result", false, "A_ARG_TYPE_Result"),
                    ("NumberReturned", false, "A_ARG_TYPE_Count"),
                    ("TotalMatches", false, "A_ARG_TYPE_Count"),
                    ("UpdateID", false, "A_ARG_TYPE_UpdateID"),
                ],
            ),
            (
                "GetSearchCapabilities",
                &[("SearchCaps", false, "SearchCapabilities")],
            ),
            (
                "GetSortCapabilities",
                &[("SortCaps", false, "SortCapabilities")],
            ),
            ("GetSystemUpdateID", &[("Id", false, "SystemUpdateID")]),
        ],
        &[
            ("A_ARG_TYPE_ObjectID", "string"),
            ("A_ARG_TYPE_BrowseFlag", "string"),
            ("A_ARG_TYPE_Filter", "string"),
            ("A_ARG_TYPE_Index", "ui4"),
            ("A_ARG_TYPE_Count", "ui4"),
            ("A_ARG_TYPE_SortCriteria", "string"),
            ("A_ARG_TYPE_Result", "string"),
            ("A_ARG_TYPE_UpdateID", "ui4"),
            ("SearchCapabilities", "string"),
            ("SortCapabilities", "string"),
            ("SystemUpdateID", "ui4"),
        ],
    )
}

pub fn connection_manager_scpd() -> String {
    scpd(
        &[
            (
                "GetProtocolInfo",
                &[
                    ("Source", false, "SourceProtocolInfo"),
                    ("Sink", false, "SinkProtocolInfo"),
                ],
            ),
            (
                "GetCurrentConnectionIDs",
                &[("ConnectionIDs", false, "CurrentConnectionIDs")],
            ),
        ],
        &[
            ("SourceProtocolInfo", "string"),
            ("SinkProtocolInfo", "string"),
            ("CurrentConnectionIDs", "string"),
        ],
    )
}

const DIDL_OPEN: &str = "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
    xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
    xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">";

fn item(entry: &Entry) -> String {
    let class = if entry.audio {
        "object.item.audioItem.musicTrack"
    } else {
        "object.item.videoItem"
    };
    let mut out = format!(
        "<item id=\"{}\" parentID=\"0\" restricted=\"1\"><dc:title>{}</dc:title>\
         <upnp:class>{class}</upnp:class>\
         <res protocolInfo=\"http-get:*:{}:{FILE_FEATURES}\" size=\"{}\">{}</res>",
        upnp::escape(&entry.id),
        upnp::escape(&entry.title),
        entry.mime,
        entry.size,
        upnp::escape(&entry.url),
    );
    if let Some(url) = &entry.transcode_url {
        out.push_str(&format!(
            "<res protocolInfo=\"http-get:*:{TRANSCODE_MIME}:{TRANSCODE_FEATURES}\">{}</res>",
            upnp::escape(url)
        ));
    }
    out.push_str("</item>");
    out
}

fn root(name: &str, children: usize) -> String {
    format!(
        "<container id=\"0\" parentID=\"-1\" restricted=\"1\" childCount=\"{children}\">\
         <dc:title>{}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>",
        upnp::escape(name)
    )
}

/// Answer a SOAP request to one of the server's services. `Err` is a UPnP
/// error code and description.
pub fn control(
    request: &str,
    server_name: &str,
    entries: &[Entry],
) -> Result<String, (u32, &'static str)> {
    let number = |name| upnp::element(request, name).and_then(|v| v.parse::<usize>().ok());
    if upnp::element(request, "Browse").is_some() {
        let object = upnp::element(request, "ObjectID").unwrap_or("0");
        let metadata = upnp::element(request, "BrowseFlag") == Some("BrowseMetadata");
        let (didl, returned, total) = match (object, metadata) {
            ("0", true) => (root(server_name, entries.len()), 1, 1),
            ("0", false) => {
                let start = number("StartingIndex").unwrap_or(0);
                // 0 asks for everything.
                let count = number("RequestedCount")
                    .filter(|n| *n > 0)
                    .unwrap_or(usize::MAX);
                let page: Vec<String> = entries.iter().skip(start).take(count).map(item).collect();
                (page.concat(), page.len(), entries.len())
            }
            (id, true) => {
                let entry = entries
                    .iter()
                    .find(|e| e.id == id)
                    .ok_or((701, "No such object"))?;
                (item(entry), 1, 1)
            }
            // Items have no children.
            (id, false) if entries.iter().any(|e| e.id == id) => (String::new(), 0, 0),
            _ => return Err((701, "No such object")),
        };
        let result = format!("{DIDL_OPEN}{didl}</DIDL-Lite>");
        return Ok(upnp::response(
            CONTENT_DIRECTORY,
            "Browse",
            &[
                ("Result", &result),
                ("NumberReturned", &returned.to_string()),
                ("TotalMatches", &total.to_string()),
                ("UpdateID", "1"),
            ],
        ));
    }
    let simple = [
        ("GetSearchCapabilities", CONTENT_DIRECTORY, "SearchCaps", ""),
        ("GetSortCapabilities", CONTENT_DIRECTORY, "SortCaps", ""),
        ("GetSystemUpdateID", CONTENT_DIRECTORY, "Id", "1"),
        (
            "GetCurrentConnectionIDs",
            CONNECTION_MANAGER,
            "ConnectionIDs",
            "0",
        ),
    ];
    for (action, service, name, value) in simple {
        if upnp::element(request, action).is_some() {
            return Ok(upnp::response(service, action, &[(name, value)]));
        }
    }
    if upnp::element(request, "GetProtocolInfo").is_some() {
        let source = "http-get:*:video/mp4:*,http-get:*:video/x-matroska:*,\
            http-get:*:video/mpeg:*,http-get:*:video/x-msvideo:*,http-get:*:video/mp2t:*,\
            http-get:*:audio/mpeg:*,http-get:*:audio/mp4:*,http-get:*:audio/flac:*,http-get:*:*:*";
        return Ok(upnp::response(
            CONNECTION_MANAGER,
            "GetProtocolInfo",
            &[("Source", source), ("Sink", "")],
        ));
    }
    Err((401, "Invalid Action"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<Entry> {
        vec![
            Entry {
                id: "3-0".into(),
                title: "Sintel & Friends.mkv".into(),
                audio: false,
                size: 1000,
                mime: "video/x-matroska",
                url: "http://h/library/3-0/file/media.mkv".into(),
                transcode_url: Some("http://h/library/3-0/ts/media.ts".into()),
            },
            Entry {
                id: "4-1".into(),
                title: "Song.flac".into(),
                audio: true,
                size: 50,
                mime: "audio/flac",
                url: "http://h/library/4-1/file/media.flac".into(),
                transcode_url: None,
            },
        ]
    }

    fn browse(object: &str, flag: &str, start: usize, count: usize) -> String {
        upnp::request(
            CONTENT_DIRECTORY,
            "Browse",
            &[
                ("ObjectID", object),
                ("BrowseFlag", flag),
                ("Filter", "*"),
                ("StartingIndex", &start.to_string()),
                ("RequestedCount", &count.to_string()),
                ("SortCriteria", ""),
            ],
        )
    }

    #[test]
    fn browsing_the_root_lists_every_file() {
        let reply = control(
            &browse("0", "BrowseDirectChildren", 0, 0),
            "Mac",
            &entries(),
        )
        .unwrap();
        assert_eq!(upnp::element(&reply, "NumberReturned"), Some("2"));
        assert_eq!(upnp::element(&reply, "TotalMatches"), Some("2"));
        let didl = upnp::unescape(upnp::element(&reply, "Result").unwrap());
        let items = upnp::elements(&didl, "item");
        assert_eq!(items.len(), 2);
        assert_eq!(
            upnp::element(items[0], "title"),
            Some("Sintel &amp; Friends.mkv")
        );
        assert_eq!(upnp::elements(items[0], "res").len(), 2);
        assert_eq!(
            upnp::element(items[1], "class"),
            Some("object.item.audioItem.musicTrack")
        );
        assert!(didl.contains("size=\"1000\">http://h/library/3-0/file/media.mkv</res>"));
    }

    #[test]
    fn browsing_pages_and_describes() {
        let reply = control(
            &browse("0", "BrowseDirectChildren", 1, 5),
            "Mac",
            &entries(),
        )
        .unwrap();
        assert_eq!(upnp::element(&reply, "NumberReturned"), Some("1"));
        assert_eq!(upnp::element(&reply, "TotalMatches"), Some("2"));

        let reply = control(&browse("0", "BrowseMetadata", 0, 0), "Mac", &entries()).unwrap();
        assert!(upnp::unescape(&reply).contains("<container id=\"0\" parentID=\"-1\""));
        let reply = control(&browse("4-1", "BrowseMetadata", 0, 0), "Mac", &entries()).unwrap();
        assert!(upnp::unescape(&reply).contains("Song.flac"));
        assert_eq!(
            control(&browse("9-9", "BrowseMetadata", 0, 0), "Mac", &entries()),
            Err((701, "No such object"))
        );
    }

    #[test]
    fn other_actions() {
        let ask = |service, action| control(&upnp::request(service, action, &[]), "Mac", &[]);
        assert!(ask(CONTENT_DIRECTORY, "GetSystemUpdateID")
            .unwrap()
            .contains("<Id>1</Id>"));
        assert!(ask(CONNECTION_MANAGER, "GetProtocolInfo")
            .unwrap()
            .contains("video/mp4"));
        assert_eq!(
            ask(CONTENT_DIRECTORY, "DestroyObject"),
            Err((401, "Invalid Action"))
        );
    }

    #[test]
    fn description_points_at_the_services() {
        let xml = device("1234", "Tom's Mac");
        assert_eq!(upnp::element(&xml, "UDN"), Some("uuid:1234"));
        assert_eq!(upnp::element(&xml, "friendlyName"), Some("Tom&apos;s Mac"));
        assert_eq!(upnp::elements(&xml, "service").len(), 2);
        assert!(content_directory_scpd().contains("<name>Browse</name>"));
        assert!(connection_manager_scpd().contains("<name>GetProtocolInfo</name>"));
    }
}
