//! Templates: an image build ends as a VM template, ready to full-clone
//! (IMG-06, IMG-10, #38).
//!
//! A template is still a Nephos VM in the pool with the Nephos tag, so this
//! goes through the same guard as every other VM call.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::client::{GuestKind, PveClient, upid_from};
use crate::error::Result;
use crate::task::Upid;

impl PveClient {
    /// Mark a Nephos VM as a template. Retry-safe: `None` when it already is
    /// one. Proxmox refuses a running VM, so stop it first.
    pub async fn make_template(&self, vmid: u32) -> Result<Option<Upid>> {
        let guest = self.require_guest(GuestKind::Vm, vmid).await?;
        if self.config.require_write_quorum
            && self.node_has_active_vm_mutations(&guest.node, vmid).await?
        {
            return Err(crate::Error::Locked {
                vmid,
                lock: "active task".into(),
            });
        }
        if is_template(&guest.config) {
            return Ok(None);
        }
        let upid = self
            .send(
                reqwest::Method::POST,
                &["nodes", &guest.node, "qemu", &vmid.to_string(), "template"],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}

/// `template` is `1` in the config once Proxmox converted the VM.
fn is_template(config: &BTreeMap<String, Value>) -> bool {
    match config.get("template") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s == "1",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn template_flag_is_recognised_in_all_shapes() {
        let config = |v: Value| {
            let mut c = BTreeMap::new();
            c.insert("template".to_owned(), v);
            c
        };
        assert!(is_template(&config(json!(1))));
        assert!(is_template(&config(json!(true))));
        assert!(is_template(&config(json!("1"))));
        assert!(!is_template(&config(json!(0))));
        assert!(!is_template(&config(json!(null))));
        assert!(!is_template(&BTreeMap::new()));
    }
}
