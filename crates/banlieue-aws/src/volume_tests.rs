// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `volume.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::error::Error;

    const VOLUMES: &str = include_str!("../tests/fixtures/ec2/describe-volumes.xml");
    const UID: &str = "0b9c5f0e-7a40-4d27-9e2c-1c3a8f5d2b11";

    fn param<'a>(request: &'a Ec2Request, key: &str) -> Option<&'a str> {
        request
            .params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn describe_by_tag_filters_on_the_tag() {
        let request = describe_volumes_by_tag("banlieue-owner-uid", UID).expect("request");
        assert_eq!(request.action, ACTION_DESCRIBE_VOLUMES);
        assert_eq!(
            param(&request, "Filter.1.Name"),
            Some("tag:banlieue-owner-uid")
        );
        assert_eq!(param(&request, "Filter.1.Value.1"), Some(UID));
        assert_eq!(request.params.len(), 2);
    }

    /// No filter would list every volume in the region: refused.
    #[test]
    fn describe_by_tag_refuses_an_empty_key_or_value() {
        assert!(matches!(
            describe_volumes_by_tag("", UID),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            describe_volumes_by_tag("banlieue-owner-uid", ""),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn delete_names_one_volume() {
        let request = delete_volume("vol-1234567890abcdef0").expect("request");
        assert_eq!(request.action, ACTION_DELETE_VOLUME);
        assert_eq!(
            request.params,
            vec![("VolumeId".to_string(), "vol-1234567890abcdef0".to_string())]
        );
    }

    #[test]
    fn delete_refuses_anything_but_a_volume_id() {
        for bad in [
            "",
            "vol-",
            "vol-xyz",
            "vol-1234567890ABCDEF0",
            "i-1234567890abcdef0",
            "vol-1234567890abcdef0&Action=TerminateInstances",
        ] {
            assert!(
                matches!(delete_volume(bad), Err(Error::Invalid(_))),
                "{bad:?} accepted"
            );
        }
        assert!(delete_volume("vol-12345678").is_ok(), "a short ID");
    }

    #[test]
    fn volume_ids_have_ec2s_shape() {
        assert!(is_volume_id("vol-1234567890abcdef0"));
        assert!(is_volume_id("vol-1234abcd"));
        assert!(!is_volume_id("vol-1234567890abcdef"));
        assert!(!is_volume_id("snap-1234567890abcdef0"));
    }

    #[test]
    fn parses_state_attachments_and_tags() {
        let volumes = parse_describe_volumes(VOLUMES).expect("parses");
        assert_eq!(volumes.len(), 2);
        let root = &volumes[0];
        assert_eq!(root.volume_id, "vol-1234567890abcdef0");
        assert_eq!(root.state, VolumeState::InUse);
        assert_eq!(root.zone_name, "ca-central-1a");
        assert_eq!(
            root.attachments,
            vec![VolumeAttachment {
                instance_id: "i-1234567890abcdef0".to_string(),
                state: "attached".to_string(),
                delete_on_termination: true,
            }]
        );
        assert_eq!(
            root.tags.get("banlieue-owner-uid").map(String::as_str),
            Some(UID)
        );
        let data = &volumes[1];
        assert_eq!(data.state, VolumeState::Available);
        assert!(data.attachments.is_empty());
    }

    #[test]
    fn an_empty_set_is_no_volumes() {
        let body = "<DescribeVolumesResponse><volumeSet/></DescribeVolumesResponse>";
        assert!(parse_describe_volumes(body).expect("parses").is_empty());
    }

    #[test]
    fn a_volume_without_an_id_is_a_decode_error() {
        let body = "<DescribeVolumesResponse><volumeSet><item><status>available</status></item></volumeSet></DescribeVolumesResponse>";
        assert!(matches!(
            parse_describe_volumes(body),
            Err(Error::Decode(_))
        ));
    }

    #[test]
    fn states_round_trip_and_only_available_or_error_is_deletable() {
        for (name, deletable, gone) in [
            ("creating", false, false),
            ("available", true, false),
            ("in-use", false, false),
            ("deleting", false, true),
            ("deleted", false, true),
            ("error", true, false),
            ("optimizing", false, false),
        ] {
            let state = VolumeState::parse(name);
            assert_eq!(state.as_str(), name);
            assert_eq!(state.is_deletable(), deletable, "{name}");
            assert_eq!(state.is_gone(), gone, "{name}");
        }
    }

    #[test]
    fn a_volume_is_tagged_undated_and_gone_once_deleting() {
        use banlieue_cloud::sweep::Tagged;
        let mut volume = Volume {
            volume_id: "vol-0123456789abcdef0".into(),
            state: VolumeState::Available,
            zone_name: String::new(),
            attachments: Vec::new(),
            tags: BTreeMap::from([("k".to_string(), "v".to_string())]),
        };
        assert_eq!(volume.tag("k"), Some("v"));
        assert_eq!(volume.created(), None, "never judged by the sweep");
        assert!(!Tagged::is_gone(&volume));
        volume.state = VolumeState::Deleting;
        assert!(Tagged::is_gone(&volume));
    }
}
