// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `vfio_grant.rs`: the decisions over the fake host, and the
//! real reads against a temporary directory (refusing links, the wrong
//! owner, a writable config, a second hard link).

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::fake::{FAKE_GPU, FAKE_GPU_GROUP, FakeHost};
    use crate::ops::{Probe, ProbeView};
    use banlieue_provider_cloud_hypervisor::vfio::NodeInfo;
    use std::cell::RefCell;
    use std::path::PathBuf;

    const GUEST: u32 = 2_000_003;
    const OTHER_GUEST: u32 = 2_000_004;

    fn config_text(classes: &str) -> String {
        format!(
            r#"
[provider]
name = "ch-a"
namespace = "banlieue-system"
kubeconfig = "/etc/banlieue/credentials/kubeconfig"
[vmm]
binary = "/usr/local/bin/cloud-hypervisor"
version = "v55.0"
firmware = "/opt/banlieue/firmware/f/CLOUDHV.fd"
[paths]
run_root = "/run/banlieue/ch"
state_root = "/var/lib/banlieue"
[guests]
uid_base = 2000000
uid_count = 1024
[storage_classes]
fast = "/srv/banlieue/ch"
[network_classes]
lan = "br0"
{classes}"#
        )
    }

    fn gpu_config() -> String {
        config_text(&format!("[device_classes]\ngpu = [\"{FAKE_GPU}\"]\n"))
    }

    fn node() -> String {
        format!("/dev/vfio/{FAKE_GPU_GROUP}")
    }

    /// The fake host behind [`GrantIo`]: its own sysfs and device nodes, a
    /// config and a request handed in as text (or the refusal the real
    /// reader would give), and every owner change recorded and applied.
    struct Fake {
        host: FakeHost,
        config: Result<String, String>,
        request: Result<String, String>,
        changes: RefCell<Vec<(PathBuf, u32)>>,
        asked: RefCell<Vec<PathBuf>>,
    }

    impl Fake {
        fn new(request: &str) -> Self {
            let host = FakeHost::debian();
            host.put_vfio_gpu();
            Self {
                host,
                config: Ok(gpu_config()),
                request: Ok(request.to_string()),
                changes: RefCell::new(Vec::new()),
                asked: RefCell::new(Vec::new()),
            }
        }
        fn hold(&self, uid: u32) {
            let mut n = self.node();
            n.uid = uid;
            n.gid = uid;
            self.host.put_vfio_node(&node(), n);
        }
        fn node(&self) -> NodeInfo {
            self.host.vfio_node(std::path::Path::new(&node())).unwrap()
        }
    }

    impl VfioView for Fake {
        fn read_link(&self, path: &Path) -> Option<PathBuf> {
            ProbeView(&self.host).read_link(path)
        }
        fn read_to_string(&self, path: &Path) -> Option<String> {
            ProbeView(&self.host).read_to_string(path)
        }
        fn list(&self, path: &Path) -> Option<Vec<String>> {
            ProbeView(&self.host).list(path)
        }
        fn node(&self, path: &Path) -> Option<NodeInfo> {
            ProbeView(&self.host).node(path)
        }
    }

    impl GrantIo for Fake {
        fn view(&self) -> &dyn VfioView {
            self
        }
        fn config_text(&self, path: &Path) -> Result<String, String> {
            assert_eq!(path, Path::new(paths::HOST_CONFIG));
            self.config.clone()
        }
        fn request_text(
            &self,
            dir: &Path,
            name: &str,
            _guests: &GuestsSection,
        ) -> Result<String, String> {
            self.asked.borrow_mut().push(dir.join(name));
            self.request.clone()
        }
        fn set_owner(
            &self,
            path: &Path,
            owner: u32,
            current: u32,
            major: u32,
        ) -> Result<(), String> {
            let mut n = self.host.vfio_node(path).ok_or("missing")?;
            assert_eq!(n.char_major, Some(major));
            if n.uid != current {
                return Err("owner changed underneath".into());
            }
            n.uid = owner;
            n.gid = owner;
            n.mode = NODE_MODE;
            self.host.put_vfio_node(&path.display().to_string(), n);
            self.changes.borrow_mut().push((path.to_path_buf(), owner));
            Ok(())
        }
    }

    /// How a refusal case breaks the fake.
    type Setup = Box<dyn Fn(&mut Fake)>;

    fn request() -> String {
        vfio::request_body(FAKE_GPU)
    }

    #[test]
    fn a_valid_request_for_a_free_device_grants_its_group() {
        let io = Fake::new(&request());
        let done = grant(&io, GUEST).unwrap();
        assert!(done.contains("granted to this unit's guest"), "{done}");
        assert_eq!(
            io.asked.borrow().as_slice(),
            [PathBuf::from(
                "/var/lib/banlieue/units/vfio-2000003.request"
            )]
        );
        let n = io.node();
        assert_eq!((n.uid, n.gid, n.mode), (GUEST, GUEST, NODE_MODE));
    }

    /// Every start re-grants: a node this uid holds is left as it is.
    #[test]
    fn a_grant_the_uid_already_holds_changes_nothing() {
        let io = Fake::new(&request());
        io.hold(GUEST);
        let done = grant(&io, GUEST).unwrap();
        assert!(done.contains("already held"), "{done}");
        assert!(io.changes.borrow().is_empty());
    }

    /// Each refusal changes nothing on the host.
    #[test]
    fn refusals_leave_the_node_alone() {
        let cases: Vec<(&str, Setup, &str)> = vec![
            ("not a guest", Box::new(|_| {}), "not a guest uid"),
            (
                "unreadable request",
                Box::new(|f| f.request = Err("a symlink".into())),
                "a symlink",
            ),
            (
                "malformed request",
                Box::new(|f| f.request = Ok("address=../../x\n".into())),
                "not a PCI address",
            ),
            (
                "undeclared device",
                Box::new(|f| f.request = Ok(vfio::request_body("0000:41:00.0"))),
                "not declared",
            ),
            (
                "untrusted config",
                Box::new(|f| f.config = Err("owned by uid 997, not root".into())),
                "not root",
            ),
            (
                "no device classes",
                Box::new(|f| f.config = Ok(config_text(""))),
                "not declared",
            ),
        ];
        for (what, setup, want) in cases {
            let mut io = Fake::new(&request());
            setup(&mut io);
            let uid = if what == "not a guest" { 1000 } else { GUEST };
            let before = io.node();
            let e = grant(&io, uid).unwrap_err().to_string();
            assert!(e.contains(want), "{what}: {e}");
            assert!(io.changes.borrow().is_empty(), "{what}");
            assert_eq!(io.node(), before, "{what}");
        }
    }

    /// The node's owner is the lock: another guest's group is not taken.
    #[test]
    fn a_group_another_guest_holds_is_refused() {
        let io = Fake::new(&request());
        io.hold(OTHER_GUEST);
        let e = grant(&io, GUEST).unwrap_err().to_string();
        assert!(e.contains("held by guest uid 2000004"), "{e}");
        assert!(io.changes.borrow().is_empty());
        assert_eq!(io.node().uid, OTHER_GUEST);
    }

    #[test]
    fn release_returns_the_uids_group_to_root() {
        let io = Fake::new(&request());
        io.hold(GUEST);
        let done = release(&io, GUEST).unwrap();
        assert!(done.contains("released /dev/vfio/1"), "{done}");
        let n = io.node();
        assert_eq!((n.uid, n.gid, n.mode), (0, 0, NODE_MODE));
        // Release never reads the provider's request.
        assert!(io.asked.borrow().is_empty());
    }

    #[test]
    fn release_leaves_other_guests_and_free_nodes_alone() {
        let io = Fake::new(&request());
        assert!(
            release(&io, GUEST)
                .unwrap()
                .contains("holds no VFIO group node")
        );
        io.hold(OTHER_GUEST);
        release(&io, GUEST).unwrap();
        assert!(io.changes.borrow().is_empty());
        assert_eq!(io.node().uid, OTHER_GUEST);
    }

    #[test]
    fn grant_then_release_round_trips() {
        let io = Fake::new(&request());
        let before = io.node();
        grant(&io, GUEST).unwrap();
        release(&io, GUEST).unwrap();
        assert_eq!(io.node(), before);
    }

    /// The verbs read nothing from root's environment.
    #[test]
    fn the_grant_verbs_take_no_environment() {
        use clap::CommandFactory;
        #[derive(clap::Parser)]
        struct Probe {
            #[command(flatten)]
            args: GrantArgs,
        }
        let cmd = Probe::command();
        for arg in cmd.get_arguments() {
            assert!(
                arg.get_env().is_none(),
                "{:?} reads the environment",
                arg.get_id()
            );
        }
        let ids: Vec<&str> = cmd.get_arguments().map(|a| a.get_id().as_str()).collect();
        assert_eq!(ids, ["uid"]);
    }

    // ---------------------------------------------- the real reads (Linux)

    fn real_io() -> RealGrantIo {
        RealGrantIo {
            config_owner: rustix::process::getuid().as_raw(),
        }
    }

    fn guests() -> GuestsSection {
        GuestsSection {
            uid_base: 2_000_000,
            uid_count: 1024,
            tpm_uid_base: None,
        }
    }

    fn write(path: &Path, text: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_config_is_read_only_from_a_file_no_one_else_can_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cloud-hypervisor.toml");
        write(&path, "x = 1\n", 0o644);
        assert_eq!(real_io().config_text(&path).unwrap(), "x = 1\n");
        write(&path, "x = 1\n", 0o664);
        assert!(
            real_io()
                .config_text(&path)
                .unwrap_err()
                .contains("writable")
        );
        let other = RealGrantIo { config_owner: 0 };
        write(&path, "x = 1\n", 0o644);
        if rustix::process::getuid().as_raw() != 0 {
            assert!(other.config_text(&path).unwrap_err().contains("not root"));
        }
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(real_io().config_text(&link).is_err(), "followed a symlink");
    }

    #[test]
    fn a_request_is_read_only_from_a_plain_file_owned_by_its_directorys_owner() {
        let dir = tempfile::tempdir().unwrap();
        let name = vfio::request_file_name(GUEST);
        let path = dir.path().join(&name);
        write(&path, &request(), 0o600);
        assert_eq!(
            real_io()
                .request_text(dir.path(), &name, &guests())
                .unwrap(),
            request()
        );

        // A second hard link: someone else could rewrite it through that.
        let alias = dir.path().join("alias");
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(
            real_io()
                .request_text(dir.path(), &name, &guests())
                .unwrap_err()
                .contains("links")
        );
        std::fs::remove_file(&alias).unwrap();

        // A symlink in its place is never followed.
        std::fs::remove_file(&path).unwrap();
        let target = dir.path().join("elsewhere");
        write(&target, &request(), 0o600);
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(
            real_io()
                .request_text(dir.path(), &name, &guests())
                .is_err()
        );

        // Nor is a symlinked directory.
        let linked_dir = dir.path().join("units-link");
        std::os::unix::fs::symlink(dir.path(), &linked_dir).unwrap();
        assert!(
            real_io()
                .request_text(&linked_dir, "elsewhere", &guests())
                .is_err()
        );
    }

    #[test]
    fn an_oversized_request_is_refused_unread() {
        let dir = tempfile::tempdir().unwrap();
        let name = vfio::request_file_name(GUEST);
        write(
            &dir.path().join(&name),
            &"a".repeat(vfio::MAX_REQUEST_BYTES + 1),
            0o600,
        );
        assert!(
            real_io()
                .request_text(dir.path(), &name, &guests())
                .unwrap_err()
                .contains("longer than")
        );
    }

    /// Only a character device of the VFIO major has its owner changed, and
    /// never through a link.
    #[test]
    fn set_owner_refuses_anything_but_a_vfio_character_device() {
        let dir = tempfile::tempdir().unwrap();
        let me = rustix::process::getuid().as_raw();
        let file = dir.path().join("1");
        write(&file, "", 0o600);
        assert!(
            real_io()
                .set_owner(&file, me, me, 241)
                .unwrap_err()
                .contains("not a vfio character device")
        );
        let link = dir.path().join("2");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        assert!(real_io().set_owner(&link, me, me, 1).is_err());
        // /dev/null is a character device, but not VFIO's.
        assert!(
            real_io()
                .set_owner(Path::new("/dev/null"), me, 0, 241)
                .unwrap_err()
                .contains("not a vfio character device")
        );
    }
}
