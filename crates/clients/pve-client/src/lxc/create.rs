//! Guarded LXC create preflight and submission.

use std::{future::Future, pin::Pin};

use crate::client::{PveClient, upid_from};
use crate::error::Result;
use crate::task::Upid;

use super::LxcCreate;

/// A guarded LXC mutation that is sent only when awaited.
pub type PreparedLxcTask<'a> = Pin<Box<dyn Future<Output = Result<Upid>> + Send + 'a>>;

/// A guarded LXC create POST that is sent only when awaited.
pub type PreparedLxcCreate<'a> = PreparedLxcTask<'a>;

impl PveClient {
    /// Create an unprivileged container in the Nephos pool with the Nephos tag.
    ///
    /// Retry-safe: `None` when the container already exists. The container is
    /// not started; call [`Self::start_lxc`] afterwards, which is also safe to
    /// retry.
    pub async fn create_lxc(&self, req: &LxcCreate) -> Result<Option<Upid>> {
        match self.prepare_lxc_create(req).await? {
            Some(post) => post.await.map(Some),
            None => Ok(None),
        }
    }

    /// Run the guarded lookups and validate the request before preparing a POST.
    /// Returns `None` for an existing container. Poll the returned future only
    /// after the VMID reservation and create intent have committed.
    pub async fn prepare_lxc_create<'a>(
        &'a self,
        req: &'a LxcCreate,
    ) -> Result<Option<PreparedLxcCreate<'a>>> {
        self.guard().check_vmid(req.vmid)?;
        req.validate()?;
        if self.find_lxc(req.vmid).await?.is_some() {
            return Ok(None);
        }
        let mut tags = vec![self.guard().tag().to_owned()];
        for tag in &req.tags {
            if tag != self.guard().tag() && !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
        let mut form: Vec<(String, String)> = vec![
            ("vmid".into(), req.vmid.to_string()),
            ("ostemplate".into(), req.ostemplate.clone()),
            ("pool".into(), self.guard().pool().to_owned()),
            ("tags".into(), tags.join(";")),
            // NET-11 requires an unprivileged container.
            ("unprivileged".into(), "1".into()),
        ];
        for (key, value) in [
            ("hostname", req.hostname.clone()),
            ("cores", req.cores.map(|v| v.to_string())),
            ("cpuunits", req.cpuunits.map(|v| v.to_string())),
            ("memory", req.memory_mib.map(|v| v.to_string())),
            ("swap", req.swap_mib.map(|v| v.to_string())),
            ("storage", req.storage.clone()),
        ] {
            if let Some(value) = value {
                form.push((key.to_owned(), value));
            }
        }
        if let (Some(storage), Some(gib)) = (&req.storage, req.rootfs_gib) {
            form.push(("rootfs".into(), format!("{storage}:{gib}")));
        }
        for (i, net) in req.nets.iter().enumerate() {
            form.push((format!("net{i}"), net.config(i)?));
        }
        Ok(Some(Box::pin(async move {
            let upid = self
                .send_owned(reqwest::Method::POST, &["nodes", &req.node, "lxc"], &form)
                .await?;
            upid_from(&upid)
        })))
    }
}
