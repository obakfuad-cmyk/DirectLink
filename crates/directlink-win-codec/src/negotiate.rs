use directlink_core::CodecProfile;
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFTEnumEx, IMFActivate, MFT_CATEGORY_VIDEO_DECODER,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_REGISTER_TYPE_INFO, MFSTARTUP_LITE, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MF_VERSION, MFMediaType_Video,
};
use windows::Win32::System::Com::{CoTaskMemFree, CoInitializeEx, COINIT_MULTITHREADED};

/// Hardware codec capabilities discovered via Windows Media Foundation `MFTEnumEx`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareCodecInventory {
    pub encoders: Vec<CodecProfile>,
    pub decoders: Vec<CodecProfile>,
    pub encoder_vendor: String,
}

/// Map a Windows MFT friendly name to a clean silicon vendor label (`NVENC`, `Intel QSV`, `AMD AMF`, or `HW MFT`).
pub fn classify_encoder_vendor(friendly_name: &str) -> &'static str {
    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") {
        "NVENC"
    } else if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        "Intel QSV"
    } else if lower.contains("amd") || lower.contains("amf") || lower.contains("radeon") {
        "AMD AMF"
    } else {
        "HW MFT"
    }
}

/// Read `MFT_FRIENDLY_NAME_Attribute` from the highest-priority hardware encoder MFT for `subtype`.
pub fn detect_hw_encoder_friendly_name(subtype: windows_core::GUID) -> Option<String> {
    // SAFETY: Balanced CoInitializeEx / MFStartup / MFShutdown scoped to this lookup.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_err() {
            return None;
        }
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        let hr = MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&out_info),
            &mut activate,
            &mut count,
        );
        let mut name = None;
        if hr.is_ok() && !activate.is_null() {
            let slice = std::slice::from_raw_parts_mut(activate, count as usize);
            if let Some(Some(act)) = slice.first() {
                let mut len = 0u32;
                if act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).is_ok() {
                    let mut buf = [0u16; 256];
                    if act
                        .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len))
                        .is_ok()
                    {
                        let end = (len as usize).min(buf.len());
                        if end > 0 {
                            name = Some(String::from_utf16_lossy(&buf[..end]));
                        }
                    }
                }
            }
            for slot in slice.iter_mut() {
                let _ = slot.take();
            }
            CoTaskMemFree(Some(activate.cast()));
        }
        let _ = MFShutdown();
        name
    }
}

/// Ordered preference ladder (`AV1 -> HEVC -> H.264`).
pub const CODEC_LADDER: &[CodecProfile] = &[
    CodecProfile::Av1High444,
    CodecProfile::Av1Main10,
    CodecProfile::Av1Main8,
    CodecProfile::HevcRext444,
    CodecProfile::HevcMain10Hdr,
    CodecProfile::HevcMain8,
    CodecProfile::H264High444,
    CodecProfile::H264High,
];

/// Negotiate the highest mutually supported profile along `CODEC_LADDER`.
pub fn negotiate_codec(
    host_encoders: &[CodecProfile],
    client_decoders: &[CodecProfile],
) -> Option<CodecProfile> {
    CODEC_LADDER
        .iter()
        .copied()
        .find(|p| host_encoders.contains(p) && client_decoders.contains(p))
}

/// Probe real Windows Media Foundation hardware video encoders and decoders installed on this PC.
pub fn probe_hardware_codecs() -> HardwareCodecInventory {
    let mut inv = HardwareCodecInventory::default();
    // SAFETY: Balanced CoInitializeEx/MFStartup/MFShutdown scoped to this probe.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_err() {
            return inv;
        }

        let probes = [
            (MFVideoFormat_AV1, CodecProfile::Av1Main8),
            (MFVideoFormat_HEVC, CodecProfile::HevcMain8),
            (MFVideoFormat_H264, CodecProfile::H264High),
        ];

        let enc_flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        let dec_flags = MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;

        for (subtype, profile) in probes {
            if has_hw_mft(MFT_CATEGORY_VIDEO_ENCODER, enc_flags, None, Some(subtype)) {
                inv.encoders.push(profile);
            }
            if has_hw_mft(MFT_CATEGORY_VIDEO_DECODER, dec_flags, Some(subtype), None) {
                inv.decoders.push(profile);
            }
        }

        let _ = MFShutdown();
    }

    if let Some(friendly) = detect_hw_encoder_friendly_name(MFVideoFormat_H264)
        .or_else(|| detect_hw_encoder_friendly_name(MFVideoFormat_HEVC))
        .or_else(|| detect_hw_encoder_friendly_name(MFVideoFormat_AV1))
    {
        inv.encoder_vendor = classify_encoder_vendor(&friendly).to_owned();
    } else if !inv.encoders.is_empty() {
        inv.encoder_vendor = "HW MFT".to_owned();
    } else {
        inv.encoder_vendor = "Software".to_owned();
    }
    inv
}

unsafe fn has_hw_mft(
    category: windows_core::GUID,
    flags: MFT_ENUM_FLAG,
    input_subtype: Option<windows_core::GUID>,
    output_subtype: Option<windows_core::GUID>,
) -> bool {
    let in_info = input_subtype.map(|sub| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: sub,
    });
    let out_info = output_subtype.map(|sub| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: sub,
    });

    let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: Pointer arguments reference valid stack structs or null; returned array freed via CoTaskMemFree.
    let hr = unsafe {
        MFTEnumEx(
            category,
            flags,
            in_info.as_ref().map(|r| r as *const _),
            out_info.as_ref().map(|r| r as *const _),
            &mut activate,
            &mut count,
        )
    };
    if hr.is_err() {
        return false;
    }

    if !activate.is_null() {
        // SAFETY: MFTEnumEx guarantees `count` initialized IMFActivate COM pointers.
        unsafe {
            let slice = std::slice::from_raw_parts_mut(activate, count as usize);
            for slot in slice.iter_mut() {
                let _ = slot.take(); // Drop COM pointer cleanly before freeing array.
            }
            CoTaskMemFree(Some(activate.cast()));
        }
    }
    count > 0
}
