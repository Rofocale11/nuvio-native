//! The XML a UPnP AV MediaServer speaks, written and read by hand: the device
//! description, the two service descriptions (SCPD), SOAP envelopes and
//! faults, and DIDL-Lite listings. Requests are tiny and fixed in shape (a
//! handful of named arguments), so a scan for an element's local name stands
//! in for a parser.

use std::fmt::Write;

/// `protocolInfo`'s fourth field for audio and video: byte seeks (`OP=01`),
/// not converted (`CI=0`), and the streaming and background transfer modes,
/// connection stalling and DLNA 1.5 (`FLAGS`).
pub(crate) const AV_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

pub(crate) const CDS: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub(crate) const CMS: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
pub(crate) const DEVICE: &str = "urn:schemas-upnp-org:device:MediaServer:1";

/// The MIME types `GetProtocolInfo` lists as sources.
const SOURCE_TYPES: &[&str] = &[
    "video/mp4",
    "video/x-matroska",
    // Matroska as Samsung TVs name it.
    "video/x-mkv",
    "video/webm",
    "video/x-msvideo",
    "video/quicktime",
    "video/mp2t",
    "video/mpeg",
    "video/x-ms-wmv",
    "audio/mpeg",
    "audio/mp4",
    "audio/flac",
    "audio/ogg",
    "audio/wav",
    "text/srt",
];

/// `text` escaped for element content or a quoted attribute. Characters XML
/// 1.0 cannot carry at all (most C0 controls; torrent names are untrusted)
/// are dropped.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The text of the first element named `name` (any namespace prefix) in
/// `body`, unescaped; empty for `<name/>`.
pub(crate) fn arg(body: &str, name: &str) -> Option<String> {
    // One pass: each `<` is looked at once, and a tag name ends at the first
    // byte that cannot be in one, so hostile bodies cost linear time.
    let mut at = 0;
    while let Some(offset) = body[at..].find('<') {
        let start = at + offset + 1;
        let len = body[start..]
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'))
            .count();
        at = start + len;
        let tag = &body[start..at];
        if tag.is_empty() || tag.rsplit(':').next() != Some(name) {
            continue;
        }
        let rest = &body[at..];
        let close = rest.find('>')?;
        if rest[..close].ends_with('/') {
            return Some(String::new());
        }
        let content = &rest[close + 1..];
        let text = &content[..content.find('<')?];
        return Some(unescape(text.trim()));
    }
    None
}

/// The action a `SOAPACTION` header names: `"urn:...:1#Browse"` is `Browse`.
pub(crate) fn soap_action(header: &str) -> &str {
    let header = header.trim().trim_matches('"');
    header.rsplit_once('#').map_or(header, |(_, action)| action)
}

/// A SOAP response to `action` of `service`; `args` are escaped already.
pub(crate) fn soap_ok(service: &str, action: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(512);
    out.push_str(ENVELOPE_START);
    let _ = write!(out, r#"<u:{action}Response xmlns:u="{service}">"#);
    for (name, value) in args {
        let _ = write!(out, "<{name}>{value}</{name}>");
    }
    let _ = write!(out, "</u:{action}Response>");
    out.push_str(ENVELOPE_END);
    out
}

/// A UPnP error (UDA 1.0 §3.2.2): 401 invalid action, 402 invalid
/// arguments, 701 no such object.
pub(crate) fn soap_fault(code: u16, description: &str) -> String {
    format!(
        "{ENVELOPE_START}<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode><errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault>{ENVELOPE_END}"
    )
}

const ENVELOPE_START: &str = r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>"#;
const ENVELOPE_END: &str = "</s:Body></s:Envelope>";

/// An entry of a Browse result.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Node {
    Container {
        id: String,
        parent: String,
        title: String,
        children: usize,
    },
    Item {
        id: String,
        parent: String,
        title: String,
        /// `object.item.videoItem` or `object.item.audioItem.musicTrack`.
        class: &'static str,
        mime: &'static str,
        size: u64,
        url: String,
        /// An SRT subtitle's URL, offered as a second `res` and as Samsung's
        /// `sec:CaptionInfoEx`.
        subtitle: Option<String>,
    },
}

/// A DIDL-Lite document of `nodes` (to be escaped again as a `Result`).
pub(crate) fn didl(nodes: &[Node]) -> String {
    let mut out = String::from(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/" xmlns:sec="http://www.sec.co.kr/">"#,
    );
    for node in nodes {
        match node {
            Node::Container {
                id,
                parent,
                title,
                children,
            } => {
                let _ = write!(
                    out,
                    r#"<container id="{}" parentID="{}" restricted="1" searchable="0" childCount="{children}"><dc:title>{}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#,
                    escape(id),
                    escape(parent),
                    escape(title),
                );
            }
            Node::Item {
                id,
                parent,
                title,
                class,
                mime,
                size,
                url,
                subtitle,
            } => {
                let _ = write!(
                    out,
                    r#"<item id="{}" parentID="{}" restricted="1"><dc:title>{}</dc:title><upnp:class>{class}</upnp:class><res protocolInfo="http-get:*:{mime}:{AV_FEATURES}" size="{size}">{}</res>"#,
                    escape(id),
                    escape(parent),
                    escape(title),
                    escape(url),
                );
                if let Some(subtitle) = subtitle {
                    let subtitle = escape(subtitle);
                    let _ = write!(
                        out,
                        r#"<res protocolInfo="http-get:*:text/srt:*">{subtitle}</res><sec:CaptionInfoEx sec:type="srt">{subtitle}</sec:CaptionInfoEx>"#
                    );
                }
                out.push_str("</item>");
            }
        }
    }
    out.push_str("</DIDL-Lite>");
    out
}

/// The root device description, served as `LOCATION`.
pub(crate) fn device(name: &str, uuid: &str) -> String {
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            r#"<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0" xmlns:sec="http://www.sec.co.kr/dlna">"#,
            "<specVersion><major>1</major><minor>0</minor></specVersion><device>",
            "<deviceType>{device}</deviceType><friendlyName>{name}</friendlyName>",
            "<manufacturer>seedpipe</manufacturer><modelName>seedpipe</modelName>",
            "<modelNumber>{version}</modelNumber><UDN>uuid:{uuid}</UDN>",
            "<dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>",
            "<sec:ProductCap>smi,DCM10,getMediaInfo.sec,getCaptionInfo.sec</sec:ProductCap>",
            "<sec:X_ProductCap>smi,DCM10,getMediaInfo.sec,getCaptionInfo.sec</sec:X_ProductCap>",
            "<serviceList>",
            "<service><serviceType>{cds}</serviceType><serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId>",
            "<SCPDURL>/dlna/cds.xml</SCPDURL><controlURL>/dlna/cds/control</controlURL><eventSubURL>/dlna/cds/event</eventSubURL></service>",
            "<service><serviceType>{cms}</serviceType><serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>",
            "<SCPDURL>/dlna/cms.xml</SCPDURL><controlURL>/dlna/cms/control</controlURL><eventSubURL>/dlna/cms/event</eventSubURL></service>",
            "</serviceList></device></root>",
        ),
        device = DEVICE,
        name = escape(name),
        version = env!("CARGO_PKG_VERSION"),
        uuid = uuid,
        cds = CDS,
        cms = CMS,
    )
}

/// An action: its name and `(argument, out, state variable)`s.
type Action = (&'static str, &'static [(&'static str, bool, &'static str)]);
/// A state variable: name, data type, whether it is evented, allowed values.
type Var = (&'static str, &'static str, bool, &'static [&'static str]);

const CDS_ACTIONS: &[Action] = &[
    (
        "Browse",
        &[
            ("ObjectID", false, "A_ARG_TYPE_ObjectID"),
            ("BrowseFlag", false, "A_ARG_TYPE_BrowseFlag"),
            ("Filter", false, "A_ARG_TYPE_Filter"),
            ("StartingIndex", false, "A_ARG_TYPE_Index"),
            ("RequestedCount", false, "A_ARG_TYPE_Count"),
            ("SortCriteria", false, "A_ARG_TYPE_SortCriteria"),
            ("Result", true, "A_ARG_TYPE_Result"),
            ("NumberReturned", true, "A_ARG_TYPE_Count"),
            ("TotalMatches", true, "A_ARG_TYPE_Count"),
            ("UpdateID", true, "A_ARG_TYPE_UpdateID"),
        ],
    ),
    (
        "GetSearchCapabilities",
        &[("SearchCaps", true, "SearchCapabilities")],
    ),
    (
        "GetSortCapabilities",
        &[("SortCaps", true, "SortCapabilities")],
    ),
    ("GetSystemUpdateID", &[("Id", true, "SystemUpdateID")]),
    (
        "X_GetFeatureList",
        &[("FeatureList", true, "A_ARG_TYPE_Featurelist")],
    ),
];

const CDS_VARS: &[Var] = &[
    ("A_ARG_TYPE_ObjectID", "string", false, &[]),
    (
        "A_ARG_TYPE_BrowseFlag",
        "string",
        false,
        &["BrowseMetadata", "BrowseDirectChildren"],
    ),
    ("A_ARG_TYPE_Filter", "string", false, &[]),
    ("A_ARG_TYPE_Index", "ui4", false, &[]),
    ("A_ARG_TYPE_Count", "ui4", false, &[]),
    ("A_ARG_TYPE_SortCriteria", "string", false, &[]),
    ("A_ARG_TYPE_Result", "string", false, &[]),
    ("A_ARG_TYPE_UpdateID", "ui4", false, &[]),
    ("A_ARG_TYPE_Featurelist", "string", false, &[]),
    ("SearchCapabilities", "string", false, &[]),
    ("SortCapabilities", "string", false, &[]),
    ("SystemUpdateID", "ui4", true, &[]),
];

const CMS_ACTIONS: &[Action] = &[
    (
        "GetProtocolInfo",
        &[
            ("Source", true, "SourceProtocolInfo"),
            ("Sink", true, "SinkProtocolInfo"),
        ],
    ),
    (
        "GetCurrentConnectionIDs",
        &[("ConnectionIDs", true, "CurrentConnectionIDs")],
    ),
    (
        "GetCurrentConnectionInfo",
        &[
            ("ConnectionID", false, "A_ARG_TYPE_ConnectionID"),
            ("RcsID", true, "A_ARG_TYPE_RcsID"),
            ("AVTransportID", true, "A_ARG_TYPE_AVTransportID"),
            ("ProtocolInfo", true, "A_ARG_TYPE_ProtocolInfo"),
            (
                "PeerConnectionManager",
                true,
                "A_ARG_TYPE_ConnectionManager",
            ),
            ("PeerConnectionID", true, "A_ARG_TYPE_ConnectionID"),
            ("Direction", true, "A_ARG_TYPE_Direction"),
            ("Status", true, "A_ARG_TYPE_ConnectionStatus"),
        ],
    ),
];

const CMS_VARS: &[Var] = &[
    ("SourceProtocolInfo", "string", true, &[]),
    ("SinkProtocolInfo", "string", true, &[]),
    ("CurrentConnectionIDs", "string", true, &[]),
    (
        "A_ARG_TYPE_ConnectionStatus",
        "string",
        false,
        &[
            "OK",
            "ContentFormatMismatch",
            "InsufficientBandwidth",
            "UnreliableChannel",
            "Unknown",
        ],
    ),
    ("A_ARG_TYPE_ConnectionManager", "string", false, &[]),
    (
        "A_ARG_TYPE_Direction",
        "string",
        false,
        &["Input", "Output"],
    ),
    ("A_ARG_TYPE_ProtocolInfo", "string", false, &[]),
    ("A_ARG_TYPE_ConnectionID", "i4", false, &[]),
    ("A_ARG_TYPE_AVTransportID", "i4", false, &[]),
    ("A_ARG_TYPE_RcsID", "i4", false, &[]),
];

/// The ContentDirectory service description.
pub(crate) fn cds_scpd() -> String {
    scpd(CDS_ACTIONS, CDS_VARS)
}

/// The ConnectionManager service description.
pub(crate) fn cms_scpd() -> String {
    scpd(CMS_ACTIONS, CMS_VARS)
}

fn scpd(actions: &[Action], vars: &[Var]) -> String {
    let mut out = String::from(
        r#"<?xml version="1.0" encoding="utf-8"?><scpd xmlns="urn:schemas-upnp-org:service-1-0"><specVersion><major>1</major><minor>0</minor></specVersion><actionList>"#,
    );
    for (name, args) in actions {
        let _ = write!(out, "<action><name>{name}</name><argumentList>");
        for (arg, output, var) in *args {
            let direction = if *output { "out" } else { "in" };
            let _ = write!(
                out,
                "<argument><name>{arg}</name><direction>{direction}</direction><relatedStateVariable>{var}</relatedStateVariable></argument>"
            );
        }
        out.push_str("</argumentList></action>");
    }
    out.push_str("</actionList><serviceStateTable>");
    for (name, kind, events, allowed) in vars {
        let events = if *events { "yes" } else { "no" };
        let _ = write!(
            out,
            r#"<stateVariable sendEvents="{events}"><name>{name}</name><dataType>{kind}</dataType>"#
        );
        if !allowed.is_empty() {
            out.push_str("<allowedValueList>");
            for value in *allowed {
                let _ = write!(out, "<allowedValue>{value}</allowedValue>");
            }
            out.push_str("</allowedValueList>");
        }
        out.push_str("</stateVariable>");
    }
    out.push_str("</serviceStateTable></scpd>");
    out
}

/// `GetProtocolInfo`'s `Source`.
pub(crate) fn source_protocols() -> String {
    SOURCE_TYPES
        .iter()
        .map(|mime| format!("http-get:*:{mime}:*"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Samsung's `X_GetFeatureList` answer: the root holds video and audio.
pub(crate) const FEATURE_LIST: &str = r#"<?xml version="1.0" encoding="utf-8"?><Features xmlns="urn:schemas-upnp-org:av:avs" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="urn:schemas-upnp-org:av:avs http://www.upnp.org/schemas/av/avs.xsd"><Feature name="samsung.com_BASICVIEW" version="1"><container id="0" type="object.item.audioItem"/><container id="0" type="object.item.videoItem"/></Feature></Features>"#;

#[cfg(test)]
mod tests {
    use super::*;

    const BROWSE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">
      <ObjectID>t/aa&amp;b</ObjectID>
      <BrowseFlag>BrowseDirectChildren</BrowseFlag>
      <Filter>*</Filter>
      <StartingIndex>0</StartingIndex>
      <RequestedCount>50</RequestedCount>
      <SortCriteria/>
    </u:Browse>
  </s:Body>
</s:Envelope>"#;

    #[test]
    fn arguments_are_read_by_local_name() {
        assert_eq!(arg(BROWSE, "ObjectID").as_deref(), Some("t/aa&b"));
        assert_eq!(
            arg(BROWSE, "BrowseFlag").as_deref(),
            Some("BrowseDirectChildren")
        );
        assert_eq!(arg(BROWSE, "RequestedCount").as_deref(), Some("50"));
        assert_eq!(arg(BROWSE, "SortCriteria").as_deref(), Some(""));
        assert_eq!(arg(BROWSE, "Missing"), None);
        // A prefixed argument, as a few control points send.
        assert_eq!(
            arg(
                "<u:Browse><u:ObjectID>0</u:ObjectID></u:Browse>",
                "ObjectID"
            )
            .as_deref(),
            Some("0")
        );
        // Truncated input finds nothing rather than panicking.
        assert_eq!(arg("<ObjectID>0", "ObjectID"), None);
        assert_eq!(arg("<ObjectID", "ObjectID"), None);
    }

    #[test]
    fn soap_actions_come_from_the_header() {
        assert_eq!(soap_action(&format!("\"{CDS}#Browse\"")), "Browse");
        assert_eq!(soap_action("Browse"), "Browse");
    }

    #[test]
    fn escape_drops_what_xml_cannot_carry() {
        assert_eq!(escape("a<b>&\"'\u{1}\tc"), "a&lt;b&gt;&amp;&quot;&apos;\tc");
    }

    #[test]
    fn browse_result_golden() {
        let nodes = [
            Node::Container {
                id: "c".into(),
                parent: "0".into(),
                title: "Continue watching".into(),
                children: 1,
            },
            Node::Item {
                id: "f/ab/1".into(),
                parent: "t/ab".into(),
                title: "S01E02 <pilot>".into(),
                class: "object.item.videoItem",
                mime: "video/x-matroska",
                size: 1234,
                url: "http://192.168.1.5:7373/dlna/media/1.ff/ab/1/S01E02.mkv".into(),
                subtitle: Some("http://192.168.1.5:7373/dlna/media/1.ee/ab/2/S01E02.srt".into()),
            },
        ];
        let expected = concat!(
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/" xmlns:sec="http://www.sec.co.kr/">"#,
            r#"<container id="c" parentID="0" restricted="1" searchable="0" childCount="1"><dc:title>Continue watching</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#,
            r#"<item id="f/ab/1" parentID="t/ab" restricted="1"><dc:title>S01E02 &lt;pilot&gt;</dc:title><upnp:class>object.item.videoItem</upnp:class>"#,
            r#"<res protocolInfo="http-get:*:video/x-matroska:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000" size="1234">http://192.168.1.5:7373/dlna/media/1.ff/ab/1/S01E02.mkv</res>"#,
            r#"<res protocolInfo="http-get:*:text/srt:*">http://192.168.1.5:7373/dlna/media/1.ee/ab/2/S01E02.srt</res>"#,
            r#"<sec:CaptionInfoEx sec:type="srt">http://192.168.1.5:7373/dlna/media/1.ee/ab/2/S01E02.srt</sec:CaptionInfoEx>"#,
            "</item></DIDL-Lite>",
        );
        assert_eq!(didl(&nodes), expected);
    }

    #[test]
    fn soap_response_and_fault_golden() {
        assert_eq!(
            soap_ok(CDS, "GetSystemUpdateID", &[("Id", "7")]),
            concat!(
                r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>"#,
                r#"<u:GetSystemUpdateIDResponse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><Id>7</Id></u:GetSystemUpdateIDResponse>"#,
                "</s:Body></s:Envelope>"
            )
        );
        let fault = soap_fault(701, "No such object");
        assert!(fault.contains(
            "<errorCode>701</errorCode><errorDescription>No such object</errorDescription>"
        ));
        assert!(fault.contains("<faultstring>UPnPError</faultstring>"));
    }

    #[test]
    fn descriptions_name_the_services_and_their_actions() {
        let device = device("seedpipe on <nas>", "1234");
        assert!(device.contains("<friendlyName>seedpipe on &lt;nas&gt;</friendlyName>"));
        assert!(device.contains("<UDN>uuid:1234</UDN>"));
        assert!(device.contains(&format!("<serviceType>{CDS}</serviceType>")));
        assert!(device.contains("<controlURL>/dlna/cms/control</controlURL>"));
        let cds = cds_scpd();
        assert!(cds.contains("<action><name>Browse</name>"));
        assert!(cds.contains(r#"<stateVariable sendEvents="yes"><name>SystemUpdateID</name>"#));
        assert!(cms_scpd().contains("<name>GetProtocolInfo</name>"));
        assert!(source_protocols().starts_with("http-get:*:video/mp4:*,"));
    }
}
