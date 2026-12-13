//! Tests first-boot vendor data for ordered add-on commands.

use nephos_core::addon::Scripts;
use nephos_prov_vm::cloudinit::{CloudInitAddon, CloudInitInput, addon_vendor_data};

#[test]
fn ordered_addons_extend_vendor_data_and_keep_their_exact_versions() {
    let mut input = CloudInitInput {
        login_user: "ubuntu".into(),
        ssh_keys: Vec::new(),
        password_hash: None,
        hostname: "example".into(),
        nameserver: None,
        search_domain: None,
        package_upgrade: true,
        serial_console: false,
        install_tailscale: true,
    };
    let dependency = Scripts {
        install: "printf '%s\\n' dependency\n".into(),
        verify: Some("echo verify-dependency".into()),
    };
    let dependent = Scripts {
        install: "echo install-dependent".into(),
        verify: None,
    };
    let addons = [
        CloudInitAddon {
            scripts: &dependency,
            version: "1.2.3",
            run_as: "root",
        },
        CloudInitAddon {
            scripts: &dependent,
            version: "4.5.6",
            run_as: &input.login_user,
        },
    ];

    let vendor = addon_vendor_data(&input, &addons).unwrap().unwrap();
    assert_eq!(
        addon_vendor_data(&input, &addons).unwrap().as_deref(),
        Some(vendor.as_str())
    );
    assert!(vendor.contains("https://tailscale.com/install.sh"));
    assert_eq!(vendor.matches("runcmd:").count(), 1);
    let line = vendor.lines().last().unwrap().strip_prefix("  - ").unwrap();
    let command: [String; 3] = serde_json::from_str(line).unwrap();
    assert_eq!(&command[..2], ["sh", "-ec"]);
    let calls: Vec<_> = command[2].lines().filter(|line| !line.is_empty()).collect();
    assert!(calls[0].starts_with("runuser --user 'root' -- env 'NEPHOS_ADDON_VERSION=1.2.3'"));
    assert!(calls[0].contains("printf '\\''%s\\n'\\'' dependency"));
    assert!(calls[2].contains("verify-dependency"));
    assert!(calls[3].starts_with("runuser --user 'ubuntu' -- env 'NEPHOS_ADDON_VERSION=4.5.6'"));
    assert!(calls[3].contains("install-dependent"));

    input.install_tailscale = false;
    let vendor = addon_vendor_data(&input, &addons).unwrap().unwrap();
    assert!(vendor.starts_with("#cloud-config\nruncmd:\n"));
    assert!(!vendor.contains("tailscale.com"));
    assert!(addon_vendor_data(&input, &[]).unwrap().is_none());
}
