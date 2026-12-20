// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `host.rs`.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::*;
    use crate::error::Error;
    use crate::instance::MAX_CLIENT_TOKEN_LEN;

    const HOSTS: &str = include_str!("../tests/fixtures/ec2/describe-hosts.xml");
    const ALLOCATE: &str = include_str!("../tests/fixtures/ec2/allocate-hosts.xml");
    const RELEASE: &str = include_str!("../tests/fixtures/ec2/release-hosts.xml");
    const OCCUPIED: &str = include_str!("../tests/fixtures/ec2/release-hosts-occupied.xml");
    const HOST: &str = "h-012a3456b7890cdef";
    const INSTANCE: &str = "i-1234567890abcdef0";
    const UID: &str = "0b9c5f0e-7a40-4d27-9e2c-1c3a8f5d2b11";
    const ZONE: &str = "ca-central-1a";
    const PROVIDER: &str = "banlieue-system.aws-ca-central-1";

    fn request() -> AllocateHostRequest {
        AllocateHostRequest {
            instance_type: "mac2-m2.metal".to_string(),
            zone_name: ZONE.to_string(),
            client_token: allocation_token_for(UID, ZONE, 1),
            tags: BTreeMap::from([(TAG_PROVIDER.to_string(), PROVIDER.to_string())]),
        }
    }

    fn get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// ADR-0196 Decision 2: one host, for named launches only, and nothing
    /// that could move or replace it. None of it is a field.
    #[test]
    fn an_allocation_always_carries_the_fixed_settings() {
        let call = request().to_request().expect("valid");
        assert_eq!(call.action, ACTION_ALLOCATE_HOSTS);
        for (key, value) in [
            ("Quantity", "1"),
            ("AutoPlacement", "off"),
            ("HostRecovery", "off"),
            ("HostMaintenance", "off"),
            ("InstanceType", "mac2-m2.metal"),
            ("AvailabilityZone", ZONE),
            ("TagSpecification.1.ResourceType", "dedicated-host"),
            ("TagSpecification.1.Tag.1.Key", TAG_PROVIDER),
            ("TagSpecification.1.Tag.1.Value", PROVIDER),
        ] {
            assert_eq!(get(&call.params, key), Some(value), "{key}");
        }
        assert_eq!(get(&call.params, "InstanceFamily"), None);
    }

    #[test]
    fn an_allocation_with_a_missing_field_is_refused() {
        for (name, broken) in [
            (
                "type",
                AllocateHostRequest {
                    instance_type: String::new(),
                    ..request()
                },
            ),
            (
                "zone",
                AllocateHostRequest {
                    zone_name: String::new(),
                    ..request()
                },
            ),
            (
                "token",
                AllocateHostRequest {
                    client_token: String::new(),
                    ..request()
                },
            ),
            (
                "long token",
                AllocateHostRequest {
                    client_token: "x".repeat(MAX_CLIENT_TOKEN_LEN + 1),
                    ..request()
                },
            ),
        ] {
            assert!(
                matches!(broken.to_request(), Err(Error::Invalid(_))),
                "{name}"
            );
        }
    }

    /// A host without the Provider's tag could be neither found nor released,
    /// and would bill until someone noticed.
    #[test]
    fn an_allocation_without_the_provider_tag_is_refused() {
        for tags in [
            BTreeMap::new(),
            BTreeMap::from([(TAG_PROVIDER.to_string(), String::new())]),
            BTreeMap::from([("Name".to_string(), "mac".to_string())]),
        ] {
            let broken = AllocateHostRequest { tags, ..request() };
            assert!(matches!(broken.to_request(), Err(Error::Invalid(_))));
        }
    }

    #[test]
    fn the_allocation_token_is_stable_and_distinct_per_attempt_zone_and_machine() {
        let token = allocation_token_for(UID, ZONE, 1);
        assert_eq!(token, allocation_token_for(UID, ZONE, 1));
        assert!(token.len() <= MAX_CLIENT_TOKEN_LEN && token.is_ascii());
        for other in [
            allocation_token_for(UID, ZONE, 2),
            allocation_token_for(UID, "ca-central-1b", 1),
            allocation_token_for("another-uid", ZONE, 1),
        ] {
            assert_ne!(token, other);
        }
    }

    #[test]
    fn host_ids_have_ec2s_shape() {
        assert!(is_host_id(HOST));
        assert!(is_host_id("h-1234abcd"));
        for bad in [
            "",
            "h-",
            "h-xyz",
            "h-012A3456B7890CDEF",
            INSTANCE,
            "h-012a3456b7890cdef&Action=TerminateInstances",
        ] {
            assert!(!is_host_id(bad), "{bad:?}");
        }
    }

    /// `DescribeHosts` documents `tag-key` and no `tag:<key>` filter.
    #[test]
    fn describe_filters_on_the_tag_key() {
        let call = describe_hosts_by_tag_key(TAG_PROVIDER).expect("valid");
        assert_eq!(call.action, ACTION_DESCRIBE_HOSTS);
        assert_eq!(
            call.params,
            vec![
                ("Filter.1.Name".to_string(), "tag-key".to_string()),
                ("Filter.1.Value.1".to_string(), TAG_PROVIDER.to_string()),
            ]
        );
        assert!(matches!(
            describe_hosts_by_tag_key(""),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn release_names_one_host_and_refuses_anything_else() {
        let call = release_host(HOST).expect("valid");
        assert_eq!(call.action, ACTION_RELEASE_HOSTS);
        assert_eq!(
            call.params,
            vec![("HostId.1".to_string(), HOST.to_string())]
        );
        assert!(matches!(release_host(INSTANCE), Err(Error::Invalid(_))));
    }

    #[test]
    fn placing_an_instance_pins_it_to_the_host() {
        let call = modify_instance_host(INSTANCE, HOST).expect("valid");
        assert_eq!(call.action, ACTION_MODIFY_INSTANCE_PLACEMENT);
        for (key, value) in [
            ("InstanceId", INSTANCE),
            ("HostId", HOST),
            ("Tenancy", "host"),
            ("Affinity", "host"),
        ] {
            assert_eq!(get(&call.params, key), Some(value), "{key}");
        }
        assert!(matches!(
            modify_instance_host("", HOST),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            modify_instance_host(INSTANCE, ""),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn parses_the_allocated_host() {
        assert_eq!(parse_allocate_hosts(ALLOCATE).expect("parses"), HOST);
        let none = "<AllocateHostsResponse><hostIdSet/></AllocateHostsResponse>";
        assert!(matches!(parse_allocate_hosts(none), Err(Error::Decode(_))));
    }

    #[test]
    fn parses_hosts() {
        let hosts = parse_describe_hosts(HOSTS).expect("parses");
        assert_eq!(hosts.len(), 2);
        let used = &hosts[0];
        assert_eq!(used.host_id, HOST);
        assert_eq!(used.state, HostState::Available);
        assert_eq!(used.zone_name, ZONE);
        assert_eq!(used.instance_type, "mac2-m2.metal");
        assert_eq!(used.instance_ids, vec![INSTANCE.to_string()]);
        assert_eq!(
            used.tags.get(TAG_PROVIDER).map(String::as_str),
            Some(PROVIDER)
        );
        assert_eq!(
            used.allocation_time,
            Some("2026-12-20T12:33:31.692Z".parse().expect("time"))
        );
        let released = &hosts[1];
        assert!(released.state.is_released());
        assert!(released.instance_ids.is_empty());
    }

    /// `available` is EC2's word for a healthy host, occupied or not.
    #[test]
    fn a_host_is_vacant_only_when_available_and_empty() {
        let hosts = parse_describe_hosts(HOSTS).expect("parses");
        assert!(!hosts[0].is_vacant(), "occupied");
        assert!(!hosts[1].is_vacant(), "released");
        let mut host = hosts[0].clone();
        host.instance_ids.clear();
        assert!(host.is_vacant());
        host.state = HostState::Pending;
        assert!(!host.is_vacant(), "scrubbing");
    }

    #[test]
    fn a_mac_host_is_releasable_24_hours_after_its_allocation() {
        let mut host = parse_describe_hosts(HOSTS).expect("parses").remove(0);
        assert_eq!(
            host.releasable_at(),
            Some("2026-12-21T12:33:31.692Z".parse().expect("time"))
        );
        host.allocation_time = None;
        assert_eq!(host.releasable_at(), None);
    }

    #[test]
    fn host_states_round_trip() {
        for name in [
            "available",
            "under-assessment",
            "permanent-failure",
            "released",
            "released-permanent-failure",
            "pending",
            "configuring",
            "a-new-one",
        ] {
            assert_eq!(HostState::parse(name).as_str(), name);
        }
        assert!(HostState::ReleasedPermanentFailure.is_released());
        assert!(!HostState::PermanentFailure.is_released());
    }

    #[test]
    fn hosts_without_an_id_or_with_a_bad_time_do_not_decode() {
        for item in [
            "<state>available</state>",
            "<hostId>h-1234abcd</hostId><allocationTime>soon</allocationTime>",
        ] {
            let body = format!(
                "<DescribeHostsResponse><hostSet><item>{item}</item></hostSet></DescribeHostsResponse>"
            );
            assert!(matches!(parse_describe_hosts(&body), Err(Error::Decode(_))));
        }
    }

    #[test]
    fn a_release_that_succeeded_is_ok() {
        assert!(parse_release_hosts(RELEASE, HOST).is_ok());
    }

    /// EC2 answers HTTP 200 and reports the failure in the body: read as
    /// success, the host would bill on with nothing to release it.
    #[test]
    fn a_refused_release_in_a_200_is_an_error() {
        let err = parse_release_hosts(OCCUPIED, HOST).expect_err("refused");
        assert!(err.is_conflict(), "{err}");
        assert!(err.to_string().contains("occupied"));
    }

    /// AWS does not document the code for a host under 24 hours old, so an
    /// unknown one must still be a refusal, never success or "retry now".
    #[test]
    fn an_unknown_release_refusal_is_an_invalid_request() {
        let body = OCCUPIED.replace("InvalidHost.Occupied", "SomethingNew");
        let err = parse_release_hosts(&body, HOST).expect_err("refused");
        assert!(matches!(err, Error::InvalidRequest(_)), "{err}");
    }

    #[test]
    fn a_release_answer_that_does_not_name_the_host_is_not_success() {
        for body in [
            "<ReleaseHostsResponse><unsuccessful/><successful/></ReleaseHostsResponse>",
            "<ReleaseHostsResponse><successful><item>h-1234abcd</item></successful></ReleaseHostsResponse>",
        ] {
            assert!(matches!(
                parse_release_hosts(body, HOST),
                Err(Error::Decode(_))
            ));
        }
    }

    #[test]
    fn mac_types_have_their_own_host_quota() {
        assert_eq!(host_quota_code("mac2-m2.metal"), Some(QUOTA_MAC2_M2_HOSTS));
        assert_eq!(host_quota_code("m7i.large"), None);
    }
}
