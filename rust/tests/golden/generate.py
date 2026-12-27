#!/usr/bin/env python3
"""Regenerate soap_cases.json from the reference Python SOAP builders.

Run from the repository root:  python3 rust/tests/golden/generate.py

The Rust handlers in rust/src/onvif/soap.rs must reproduce every `expected`
string byte for byte (see the `golden_cases_match_python` test).
"""
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT))

from app.onvif_handlers import OnvifContext, dispatch_device, dispatch_media  # noqa: E402

CAM = "8c058bc4-1111-4222-8333-444455556666"
TDS = "http://www.onvif.org/ver10/device/wsdl"
TRT = "http://www.onvif.org/ver10/media/wsdl"


def soap(action, ns, inner=""):
    return (
        '<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">'
        f'<s:Body><a:{action} xmlns:a="{ns}">{inner}</a:{action}></s:Body>'
        "</s:Envelope>"
    )


CONTEXTS = {
    "main": dict(width=1920, height=1080, fps=30.0, video_bitrate_kbps=4096,
                 audio_bitrate_kbps=128, server_port=12001),
    "sub": dict(width=1280, height=720, fps=29.97, video_bitrate_kbps=2560,
                audio_bitrate_kbps=64, sub_profile=True, server_port=80,
                shared_video_id="shared-1"),
    "hostile": dict(width=640, height=480, fps=15.0, video_bitrate_kbps=512,
                    audio_bitrate_kbps=64, server_port=12999,
                    manufacturer='Evil <Cam> & "Co"'),
}

REQUESTS = [
    ("device", soap("GetDeviceInformation", TDS)),
    ("device", soap("GetCapabilities", TDS)),
    ("device", soap("GetServices", TDS)),
    ("device", soap("GetScopes", TDS)),
    ("device", "this is not xml"),
    ("device", ""),
    ("media", soap("GetProfiles", TRT)),
    ("media", soap("GetStreamUri", TRT, "<a:ProfileToken>Profile_1</a:ProfileToken>")),
    ("media", soap("GetStreamUri", TRT, "<a:ProfileToken>Profile_2</a:ProfileToken>")),
    ("media", soap("GetStreamUri", TRT)),
    ("media", soap("GetSnapshotUri", TRT, "<a:ProfileToken>Profile_1</a:ProfileToken>")),
    ("media", soap("GetVideoSources", TRT)),
    ("media", soap("GetAudioSources", TRT)),
    ("media", soap("GetAudioSourceConfigurations", TRT)),
    ("media", soap("GetAudioEncoderConfigurations", TRT)),
    ("media", soap("GetVideoEncoderConfigurations", TRT)),
    ("media", "<broken"),
    # SOAP 1.1 envelope: the Body is not in the SOAP 1.2 namespace.
    ("media", '<e:Envelope xmlns:e="http://schemas.xmlsoap.org/soap/envelope/">'
              f'<e:Body><GetProfiles xmlns="{TRT}"/></e:Body></e:Envelope>'),
]

cases = []
for name, kwargs in CONTEXTS.items():
    ctx = OnvifContext(camera_id=CAM, rtsp_url=f"rtsp://192.168.1.10:8554/{CAM}", **kwargs)
    for service, request in REQUESTS:
        fn = dispatch_device if service == "device" else dispatch_media
        cases.append({
            "context": name,
            "ctx": {"camera_id": CAM, "rtsp_url": ctx.rtsp_url, **kwargs},
            "service": service,
            "request": request,
            "host": "192.168.1.10",
            "port": kwargs["server_port"],
            "expected": fn(ctx, request, "192.168.1.10", kwargs["server_port"]),
        })

out = Path(__file__).with_name("soap_cases.json")
out.write_text(json.dumps(cases, indent=1, ensure_ascii=False) + "\n")
print(f"wrote {len(cases)} cases to {out}")
