//! macOS privacy permissions (TCC).

use super::ffi::*;
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use glide_core::platform::{PermissionProbe, Permissions};
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeAudio: *const AnyObject;
}

/// `AVAuthorizationStatusAuthorized`.
const AV_AUTHORIZED: isize = 3;

pub struct MacPermissions;

fn microphone_authorized() -> bool {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else {
        return true;
    };
    // SAFETY: `AVMediaTypeAudio` is a constant NSString exported by AVFoundation;
    // `authorizationStatusForMediaType:` returns an NSInteger.
    let status: isize = unsafe {
        let media = AVMediaTypeAudio;
        if media.is_null() {
            return true;
        }
        msg_send![cls, authorizationStatusForMediaType: &*media]
    };
    status == AV_AUTHORIZED
}

impl PermissionProbe for MacPermissions {
    fn check(&self) -> Permissions {
        // SAFETY: side-effect-free status queries.
        unsafe {
            Permissions {
                accessibility: AXIsProcessTrusted() != 0,
                screen_recording: CGPreflightScreenCaptureAccess(),
                microphone: microphone_authorized(),
            }
        }
    }

    fn request(&self) {
        let key = CFString::from_static_string("AXTrustedCheckOptionPrompt");
        let opts = CFDictionary::from_CFType_pairs(&[(
            key.as_CFType(),
            CFBoolean::true_value().as_CFType(),
        )]);
        // SAFETY: valid options dictionary; both calls only show system prompts.
        unsafe {
            AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef());
            if !CGPreflightScreenCaptureAccess() {
                CGRequestScreenCaptureAccess();
            }
        }
        // The microphone prompt appears automatically the first time audio
        // capture starts (glide-voice), so it is not requested here.
    }
}
