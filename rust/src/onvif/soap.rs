//! Pure SOAP response builders: take an [`OnvifContext`], return XML strings.
//!
//! The output is byte-identical to the original Python implementation; the
//! `golden_cases_match_python` test pins that down. NVRs can be picky about
//! these responses, so change them with care.

use crate::schemas::{
    SUB_PROFILE_BITRATE_KBPS, SUB_PROFILE_FPS, SUB_PROFILE_HEIGHT, SUB_PROFILE_WIDTH,
};
use crate::util::{pyfloat, short, unix_now, utc_civil};

const SOAP12_NS: &str = "http://www.w3.org/2003/05/soap-envelope";

/// Per-camera state needed to render ONVIF responses.
#[derive(Debug, Clone, PartialEq)]
pub struct OnvifContext {
    pub camera_id: String,
    pub rtsp_url: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub sub_profile: bool,
    pub manufacturer: String,
    pub shared_video_id: Option<String>,
    /// The ONVIF port; part of the reported model name.
    pub server_port: u16,
}

impl OnvifContext {
    pub fn model(&self) -> String {
        format!("{}-{}", self.server_port, short(&self.camera_id))
    }

    pub fn serial_number(&self) -> &str {
        &self.camera_id
    }

    pub fn hardware_id(&self) -> String {
        format!("dopiz-{}", short(&self.camera_id))
    }

    pub fn snapshot_id(&self) -> &str {
        self.shared_video_id.as_deref().unwrap_or(&self.camera_id)
    }
}

/// Escape text for use inside an XML element.
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <soap:Envelope xmlns:soap=\"http://www.w3.org/2003/05/soap-envelope\"\n               \
         xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"\n               \
         xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\"\n               \
         xmlns:tt=\"http://www.onvif.org/ver10/schema\">\n  \
         <soap:Body>{body}</soap:Body>\n\
         </soap:Envelope>"
    )
}

/// Local name of the first element inside the SOAP 1.2 Body.
pub fn parse_action(xml: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let body = root
        .descendants()
        .filter(|n| n.is_element() && *n != root)
        .find(|n| n.tag_name().name() == "Body" && n.tag_name().namespace() == Some(SOAP12_NS))?;
    let action = body.children().find(|n| n.is_element())?;
    Some(action.tag_name().name().to_string())
}

/// Text of the first `ProfileToken` element anywhere in the request.
pub fn extract_profile_token(xml: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let node = doc.descendants().find(|n| {
        n.is_element()
            && (n.tag_name().name().contains("ProfileToken")
                || n.tag_name().namespace().is_some_and(|ns| ns.contains("ProfileToken")))
    })?;
    node.first_child().filter(|c| c.is_text()).and_then(|c| c.text()).map(String::from)
}

// ── Device service ─────────────────────────────────────────────────────────
pub fn get_device_information(ctx: &OnvifContext) -> String {
    // The manufacturer is user-supplied: everything interpolated is escaped.
    envelope(&format!(
        "<tds:GetDeviceInformationResponse>\
         <tds:Manufacturer>{}</tds:Manufacturer>\
         <tds:Model>{}</tds:Model>\
         <tds:FirmwareVersion>1.0.2</tds:FirmwareVersion>\
         <tds:SerialNumber>{}</tds:SerialNumber>\
         <tds:HardwareId>{}</tds:HardwareId>\
         </tds:GetDeviceInformationResponse>",
        escape(&ctx.manufacturer),
        escape(&ctx.model()),
        escape(ctx.serial_number()),
        escape(&ctx.hardware_id()),
    ))
}

pub fn get_system_date_and_time(unix: i64) -> String {
    let (year, month, day, hour, minute, second) = utc_civil(unix);
    envelope(&format!(
        "<tds:GetSystemDateAndTimeResponse>\
         <tds:SystemDateAndTime>\
         <tt:DateTimeType>NTP</tt:DateTimeType>\
         <tt:DaylightSavings>false</tt:DaylightSavings>\
         <tt:TimeZone><tt:TZ>UTC</tt:TZ></tt:TimeZone>\
         <tt:UTCDateTime>\
         <tt:Time><tt:Hour>{hour}</tt:Hour><tt:Minute>{minute}</tt:Minute><tt:Second>{second}</tt:Second></tt:Time>\
         <tt:Date><tt:Year>{year}</tt:Year><tt:Month>{month}</tt:Month><tt:Day>{day}</tt:Day></tt:Date>\
         </tt:UTCDateTime>\
         </tds:SystemDateAndTime>\
         </tds:GetSystemDateAndTimeResponse>"
    ))
}

pub fn get_capabilities(server_ip: &str, port: u16) -> String {
    envelope(&format!(
        "<tds:GetCapabilitiesResponse><tds:Capabilities>\
         <tt:Device><tt:XAddr>http://{server_ip}:{port}/onvif/device_service</tt:XAddr></tt:Device>\
         <tt:Media><tt:XAddr>http://{server_ip}:{port}/onvif/media_service</tt:XAddr></tt:Media>\
         </tds:Capabilities></tds:GetCapabilitiesResponse>"
    ))
}

pub fn get_services(server_ip: &str, port: u16) -> String {
    envelope(&format!(
        "<tds:GetServicesResponse>\
         <tds:Service>\
         <tds:Namespace>http://www.onvif.org/ver10/device/wsdl</tds:Namespace>\
         <tds:XAddr>http://{server_ip}:{port}/onvif/device_service</tds:XAddr>\
         <tds:Version><tt:Major>2</tt:Major><tt:Minor>0</tt:Minor></tds:Version>\
         </tds:Service>\
         <tds:Service>\
         <tds:Namespace>http://www.onvif.org/ver10/media/wsdl</tds:Namespace>\
         <tds:XAddr>http://{server_ip}:{port}/onvif/media_service</tds:XAddr>\
         <tds:Version><tt:Major>2</tt:Major><tt:Minor>0</tt:Minor></tds:Version>\
         </tds:Service>\
         </tds:GetServicesResponse>"
    ))
}

// ── Media service ──────────────────────────────────────────────────────────
#[allow(clippy::too_many_arguments)]
fn build_profile_xml(
    ctx: &OnvifContext,
    token: &str,
    name: &str,
    width: u32,
    height: u32,
    fps: &str,
    vkbps: u32,
    vsource_token: &str,
    vencoder_token: &str,
) -> String {
    let akbps = ctx.audio_bitrate_kbps;
    format!(
        "<trt:Profiles token=\"{token}\" fixed=\"true\">\
         <tt:Name>{name}</tt:Name>\
         <tt:VideoSourceConfiguration token=\"{vsource_token}\">\
         <tt:Name>VideoSourceConfig</tt:Name>\
         <tt:SourceToken>VideoSource_1</tt:SourceToken>\
         <tt:Bounds x=\"0\" y=\"0\" width=\"{width}\" height=\"{height}\"/>\
         </tt:VideoSourceConfiguration>\
         <tt:VideoEncoderConfiguration token=\"{vencoder_token}\">\
         <tt:Name>VideoEncoderConfig</tt:Name><tt:Encoding>H264</tt:Encoding>\
         <tt:Resolution><tt:Width>{width}</tt:Width><tt:Height>{height}</tt:Height></tt:Resolution>\
         <tt:Quality>5</tt:Quality>\
         <tt:RateControl><tt:FrameRateLimit>{fps}</tt:FrameRateLimit><tt:BitrateLimit>{vkbps}</tt:BitrateLimit></tt:RateControl>\
         </tt:VideoEncoderConfiguration>\
         <tt:AudioSourceConfiguration token=\"AudioSource_1\">\
         <tt:Name>AudioSourceConfig</tt:Name><tt:SourceToken>AudioSource_1</tt:SourceToken>\
         </tt:AudioSourceConfiguration>\
         <tt:AudioEncoderConfiguration token=\"AudioEncoder_1\">\
         <tt:Name>AudioEncoderConfig</tt:Name><tt:Encoding>AAC</tt:Encoding>\
         <tt:Bitrate>{akbps}</tt:Bitrate><tt:SampleRate>16000</tt:SampleRate>\
         <tt:SessionTimeout>PT60S</tt:SessionTimeout>\
         </tt:AudioEncoderConfiguration>\
         <tt:AudioOutputConfiguration token=\"AudioOutput_1\">\
         <tt:Name>AudioOutputConfig</tt:Name><tt:OutputToken>AudioOutput_1</tt:OutputToken>\
         </tt:AudioOutputConfiguration>\
         </trt:Profiles>"
    )
}

pub fn get_profiles(ctx: &OnvifContext) -> String {
    let mut profiles = build_profile_xml(
        ctx,
        "Profile_1",
        "MainProfile",
        ctx.width,
        ctx.height,
        &pyfloat(ctx.fps),
        ctx.video_bitrate_kbps,
        "VideoSource_1",
        "VideoEncoder_1",
    );
    if ctx.sub_profile {
        profiles.push_str(&build_profile_xml(
            ctx,
            "Profile_2",
            "SubProfile_360p",
            SUB_PROFILE_WIDTH,
            SUB_PROFILE_HEIGHT,
            &SUB_PROFILE_FPS.to_string(),
            SUB_PROFILE_BITRATE_KBPS,
            "VideoSource_2",
            "VideoEncoder_2",
        ));
    }
    envelope(&format!("<trt:GetProfilesResponse>{profiles}</trt:GetProfilesResponse>"))
}

pub fn get_stream_uri(ctx: &OnvifContext, profile_token: Option<&str>) -> String {
    let rtsp_url = if ctx.sub_profile && profile_token == Some("Profile_2") {
        ctx.rtsp_url.replace(&format!("/{}", ctx.camera_id), &format!("/{}_sub", ctx.camera_id))
    } else {
        ctx.rtsp_url.clone()
    };
    envelope(&format!(
        "<trt:GetStreamUriResponse><trt:MediaUri>\
         <tt:Uri>{rtsp_url}</tt:Uri>\
         <tt:InvalidAfterConnect>false</tt:InvalidAfterConnect>\
         <tt:InvalidAfterReboot>false</tt:InvalidAfterReboot>\
         <tt:Timeout>PT60S</tt:Timeout>\
         </trt:MediaUri></trt:GetStreamUriResponse>"
    ))
}

pub fn get_snapshot_uri(server_ip: &str, port: u16) -> String {
    envelope(&format!(
        "<trt:GetSnapshotUriResponse><trt:MediaUri>\
         <tt:Uri>http://{server_ip}:{port}/snapshot.jpg</tt:Uri>\
         <tt:InvalidAfterConnect>false</tt:InvalidAfterConnect>\
         <tt:InvalidAfterReboot>false</tt:InvalidAfterReboot>\
         <tt:Timeout>PT10S</tt:Timeout>\
         </trt:MediaUri></trt:GetSnapshotUriResponse>"
    ))
}

pub fn get_video_sources(ctx: &OnvifContext) -> String {
    envelope(&format!(
        "<trt:GetVideoSourcesResponse>\
         <trt:VideoSources token=\"VideoSource_1\">\
         <tt:Framerate>{}</tt:Framerate>\
         <tt:Resolution><tt:Width>{}</tt:Width><tt:Height>{}</tt:Height></tt:Resolution>\
         </trt:VideoSources>\
         </trt:GetVideoSourcesResponse>",
        pyfloat(ctx.fps),
        ctx.width,
        ctx.height
    ))
}

pub fn get_audio_sources() -> String {
    envelope(
        "<trt:GetAudioSourcesResponse>\
         <trt:AudioSources token=\"AudioSource_1\"><tt:Channels>1</tt:Channels></trt:AudioSources>\
         </trt:GetAudioSourcesResponse>",
    )
}

pub fn get_audio_source_configurations() -> String {
    envelope(
        "<trt:GetAudioSourceConfigurationsResponse>\
         <trt:Configurations token=\"AudioSource_1\">\
         <tt:Name>AudioSourceConfig</tt:Name><tt:SourceToken>AudioSource_1</tt:SourceToken>\
         </trt:Configurations></trt:GetAudioSourceConfigurationsResponse>",
    )
}

pub fn get_audio_encoder_configurations(ctx: &OnvifContext) -> String {
    envelope(&format!(
        "<trt:GetAudioEncoderConfigurationsResponse>\
         <trt:Configurations token=\"AudioEncoder_1\">\
         <tt:Name>AudioEncoderConfig</tt:Name><tt:Encoding>AAC</tt:Encoding>\
         <tt:Bitrate>{}</tt:Bitrate>\
         <tt:SampleRate>16000</tt:SampleRate><tt:SessionTimeout>PT60S</tt:SessionTimeout>\
         </trt:Configurations>\
         </trt:GetAudioEncoderConfigurationsResponse>",
        ctx.audio_bitrate_kbps
    ))
}

// ── Dispatch ───────────────────────────────────────────────────────────────
/// Unknown (or unparseable) actions get an empty `<Action>Response/>`.
fn empty_response(prefix: &str, action: Option<&str>) -> String {
    envelope(&format!("<{prefix}:{}Response/>", action.unwrap_or("None")))
}

pub fn dispatch_device(ctx: &OnvifContext, xml: &str, server_ip: &str, port: u16) -> String {
    let action = parse_action(xml);
    match action.as_deref() {
        Some("GetDeviceInformation") => get_device_information(ctx),
        Some("GetCapabilities") => get_capabilities(server_ip, port),
        Some("GetSystemDateAndTime") => get_system_date_and_time(unix_now()),
        Some("GetServices") => get_services(server_ip, port),
        other => empty_response("tds", other),
    }
}

pub fn dispatch_media(ctx: &OnvifContext, xml: &str, server_ip: &str, port: u16) -> String {
    let action = parse_action(xml);
    match action.as_deref() {
        Some("GetProfiles") => get_profiles(ctx),
        Some("GetStreamUri") => get_stream_uri(ctx, extract_profile_token(xml).as_deref()),
        Some("GetSnapshotUri") => get_snapshot_uri(server_ip, port),
        Some("GetVideoSources") => get_video_sources(ctx),
        Some("GetAudioSources") => get_audio_sources(),
        Some("GetAudioSourceConfigurations") => get_audio_source_configurations(),
        Some("GetAudioEncoderConfigurations") => get_audio_encoder_configurations(ctx),
        other => empty_response("trt", other),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const CAM: &str = "8c058bc4-0000-4000-8000-000000000001";
    const TDS: &str = "http://www.onvif.org/ver10/device/wsdl";
    const TRT: &str = "http://www.onvif.org/ver10/media/wsdl";

    pub(crate) fn request(action: &str, ns: &str, inner: &str) -> String {
        format!(
            "<soap:Envelope xmlns:soap=\"{SOAP12_NS}\"><soap:Body>\
             <a:{action} xmlns:a=\"{ns}\">{inner}</a:{action}></soap:Body></soap:Envelope>"
        )
    }

    pub(crate) fn ctx() -> OnvifContext {
        OnvifContext {
            camera_id: CAM.into(),
            rtsp_url: format!("rtsp://192.168.1.10:8554/{CAM}"),
            width: 1920,
            height: 1080,
            fps: 30.0,
            video_bitrate_kbps: 4000,
            audio_bitrate_kbps: 128,
            sub_profile: false,
            manufacturer: "MockONVIF".into(),
            shared_video_id: None,
            server_port: 12345,
        }
    }

    /// Text of every element with this local name.
    fn texts(xml: &str, name: &str) -> Vec<String> {
        let doc = roxmltree::Document::parse(xml).expect("response must be well-formed XML");
        doc.descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == name)
            .map(|n| n.text().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn golden_cases_match_python() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/golden/soap_cases.json")).unwrap();
        let cases = cases.as_array().unwrap();
        assert!(cases.len() >= 50);
        for case in cases {
            let c = &case["ctx"];
            let ctx = OnvifContext {
                camera_id: c["camera_id"].as_str().unwrap().into(),
                rtsp_url: c["rtsp_url"].as_str().unwrap().into(),
                width: c["width"].as_u64().unwrap() as u32,
                height: c["height"].as_u64().unwrap() as u32,
                fps: c["fps"].as_f64().unwrap(),
                video_bitrate_kbps: c["video_bitrate_kbps"].as_u64().unwrap() as u32,
                audio_bitrate_kbps: c["audio_bitrate_kbps"].as_u64().unwrap() as u32,
                sub_profile: c["sub_profile"].as_bool().unwrap_or(false),
                manufacturer: c["manufacturer"].as_str().unwrap_or("MockONVIF").into(),
                shared_video_id: c["shared_video_id"].as_str().map(String::from),
                server_port: c["server_port"].as_u64().unwrap() as u16,
            };
            let request = case["request"].as_str().unwrap();
            let host = case["host"].as_str().unwrap();
            let port = case["port"].as_u64().unwrap() as u16;
            let actual = match case["service"].as_str().unwrap() {
                "device" => dispatch_device(&ctx, request, host, port),
                _ => dispatch_media(&ctx, request, host, port),
            };
            assert_eq!(
                actual,
                case["expected"].as_str().unwrap(),
                "context={} request={request}",
                case["context"]
            );
        }
    }

    #[test]
    fn device_information() {
        let mut c = ctx();
        c.manufacturer = "Axis Communications".into();
        let xml = dispatch_device(&c, &request("GetDeviceInformation", TDS, ""), "1.2.3.4", 12345);
        assert_eq!(texts(&xml, "Manufacturer"), ["Axis Communications"]);
        assert_eq!(texts(&xml, "SerialNumber"), [CAM]);
        assert_eq!(texts(&xml, "Model"), ["12345-8c058bc4"]);
        assert_eq!(texts(&xml, "HardwareId"), ["dopiz-8c058bc4"]);
    }

    #[test]
    fn hostile_manufacturer_is_escaped() {
        for hostile in ["Evil <Cam> & \"Co\"", "<script>alert(1)</script>", "a&b<c>d"] {
            let mut c = ctx();
            c.manufacturer = hostile.into();
            let xml = dispatch_device(&c, &request("GetDeviceInformation", TDS, ""), "1.2.3.4", 12345);
            assert_eq!(texts(&xml, "Manufacturer"), [hostile]);
            assert!(!xml.contains("<script>"));
        }
    }

    #[test]
    fn capabilities_xaddrs() {
        let xml = dispatch_device(&ctx(), &request("GetCapabilities", TDS, ""), "10.0.0.9", 12001);
        assert_eq!(
            texts(&xml, "XAddr"),
            ["http://10.0.0.9:12001/onvif/device_service", "http://10.0.0.9:12001/onvif/media_service"]
        );
    }

    #[test]
    fn system_date_and_time() {
        let xml = get_system_date_and_time(1_700_000_000);
        assert_eq!(texts(&xml, "Year"), ["2023"]);
        assert_eq!(texts(&xml, "Month"), ["11"]);
        assert_eq!(texts(&xml, "Day"), ["14"]);
        assert_eq!(texts(&xml, "Hour"), ["22"]);
        assert_eq!(texts(&xml, "Minute"), ["13"]);
        assert_eq!(texts(&xml, "Second"), ["20"]);
        let live = dispatch_device(&ctx(), &request("GetSystemDateAndTime", TDS, ""), "h", 1);
        assert_eq!(texts(&live, "TZ"), ["UTC"]);
    }

    #[test]
    fn stream_uri_per_profile() {
        let mut c = ctx();
        let main = request("GetStreamUri", TRT, "<a:ProfileToken>Profile_1</a:ProfileToken>");
        let sub = request("GetStreamUri", TRT, "<a:ProfileToken>Profile_2</a:ProfileToken>");
        assert_eq!(texts(&dispatch_media(&c, &main, "h", 1), "Uri"), [c.rtsp_url.clone()]);
        // Profile_2 without a sub stream falls back to the main stream.
        assert_eq!(texts(&dispatch_media(&c, &sub, "h", 1), "Uri"), [c.rtsp_url.clone()]);
        c.sub_profile = true;
        assert_eq!(
            texts(&dispatch_media(&c, &sub, "h", 1), "Uri"),
            [format!("rtsp://192.168.1.10:8554/{CAM}_sub")]
        );
    }

    #[test]
    fn profiles() {
        let mut c = ctx();
        c.width = 1280;
        c.height = 720;
        c.fps = 25.0;
        c.video_bitrate_kbps = 2500;
        let xml = dispatch_media(&c, &request("GetProfiles", TRT, ""), "h", 1);
        assert_eq!(texts(&xml, "Width"), ["1280"]);
        assert_eq!(texts(&xml, "FrameRateLimit"), ["25.0"]);
        assert_eq!(texts(&xml, "BitrateLimit"), ["2500"]);

        c.sub_profile = true;
        let xml = dispatch_media(&c, &request("GetProfiles", TRT, ""), "h", 1);
        assert_eq!(texts(&xml, "Width"), ["1280", "640"]);
        assert_eq!(texts(&xml, "Height"), ["720", "360"]);
        assert_eq!(texts(&xml, "FrameRateLimit"), ["25.0", "24"]);
        assert_eq!(texts(&xml, "BitrateLimit"), ["2500", "750"]);
        assert!(xml.contains("token=\"Profile_2\""));
    }

    #[test]
    fn unknown_action_gets_empty_response() {
        let xml = dispatch_device(&ctx(), &request("GetScopes", TDS, ""), "h", 1);
        assert!(xml.contains("<soap:Body><tds:GetScopesResponse/></soap:Body>"));
        roxmltree::Document::parse(&xml).unwrap();
    }

    #[test]
    fn action_parsing() {
        assert_eq!(parse_action(&request("GetProfiles", TRT, "")).as_deref(), Some("GetProfiles"));
        assert_eq!(parse_action("not xml"), None);
        assert_eq!(parse_action(&format!("<s:Envelope xmlns:s=\"{SOAP12_NS}\"><s:Body/></s:Envelope>")), None);
    }
}
