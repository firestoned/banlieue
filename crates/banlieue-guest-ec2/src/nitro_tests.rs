// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `nitro.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    /// Values printed by a C program compiled against the kernel's
    /// `include/uapi/linux/nitro_enclaves.h` (phase 0); arm64 uses the same
    /// generic encoding, and the same numbers ran live there.
    #[test]
    fn ioctl_numbers_match_the_kernel_header() {
        assert_eq!(NE_CREATE_VM, 0x8008_ae20);
        assert_eq!(NE_ADD_VCPU, 0xc004_ae21);
        assert_eq!(NE_GET_IMAGE_LOAD_INFO, 0xc010_ae22);
        assert_eq!(NE_SET_USER_MEMORY_REGION, 0x4018_ae23);
        assert_eq!(NE_START_ENCLAVE, 0xc010_ae24);
    }

    #[test]
    fn the_structs_have_the_kernels_layout() {
        assert_eq!(size_of::<NeImageLoadInfo>(), 16);
        assert_eq!(size_of::<NeUserMemoryRegion>(), 24);
        assert_eq!(size_of::<NeEnclaveStartInfo>(), 16);
    }

    #[test]
    fn production_mode_is_flags_zero() {
        assert_eq!(NE_ENCLAVE_PRODUCTION_MODE, 0);
    }

    /// The driver's debug start flag (0x01) is never named in this crate's
    /// sources, so nothing can send it.
    #[test]
    fn no_source_defines_the_debug_flag() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let needle = ["NE_ENCLAVE_", "DEBUG_MODE"].concat();
        for entry in std::fs::read_dir(dir).expect("src") {
            let path = entry.expect("entry").path();
            let text = std::fs::read_to_string(&path).expect("read");
            assert!(
                !text.contains(&needle),
                "{} names the debug flag",
                path.display()
            );
        }
    }

    #[test]
    fn heartbeat_constants_are_aws_inits() {
        assert_eq!(VMADDR_CID_PARENT, 3);
        assert_eq!(HEARTBEAT_PORT, 9000);
        assert_eq!(HEARTBEAT_BYTE, 0xB7);
    }

    #[test]
    fn driver_errnos_have_names() {
        assert_eq!(ne_error_name(256), Some("NE_ERR_VCPU_ALREADY_USED"));
        assert_eq!(ne_error_name(263), Some("NE_ERR_MEM_NOT_HUGE_PAGE"));
        assert_eq!(ne_error_name(268), Some("NE_ERR_ENCLAVE_MEM_MIN_SIZE"));
        assert_eq!(ne_error_name(269), Some("NE_ERR_FULL_CORES_NOT_USED"));
        assert_eq!(ne_error_name(272), Some("NE_ERR_NO_CPUS_AVAIL_IN_POOL"));
        assert_eq!(ne_error_name(275), Some("NE_ERR_INVALID_ENCLAVE_CID"));
        assert_eq!(ne_error_name(276), None);
        assert_eq!(ne_error_name(libc::ENOMEM), None);
        assert_eq!(ne_error_name(i32::MIN), None);
    }
}
