//! Proxmox appliance (LXC) templates: `GET/POST /nodes/{node}/aplinfo`.

use serde::Deserialize;

use super::{StorageContent, valid_storage};
use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::task::Upid;

#[derive(Deserialize)]
struct Appliance {
    template: String,
}

impl PveClient {
    /// Ensure the newest appliance template whose filename starts with `prefix`
    /// (e.g. `debian-13-standard`) is on `storage` of `node`.
    ///
    /// Uses lexicographic filename order to choose the newest template. Returns
    /// its volume ID (e.g. `local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst`)
    /// and the download task when one starts, or `None` when the completed volume
    /// already exists.
    ///
    /// Any authenticated caller can read the appliance catalog. Listing storage
    /// content requires `Datastore.Audit` or `Datastore.AllocateSpace` on
    /// `/storage/{storage}`. Starting a download also requires
    /// `Datastore.AllocateTemplate` there. The storage must be enabled on `node`
    /// and support `vztmpl` content.
    ///
    /// Persist the returned UPID before polling with [`Self::wait_task`] and wait
    /// for success before using the volume. The storage check sees completed
    /// downloads. If a download response is lost, retrying before the file is
    /// published can start redundant workers. Proxmox verifies the checksum
    /// before publishing each successful download to the template's destination.
    pub async fn ensure_appliance(
        &self,
        node: &str,
        storage: &str,
        prefix: &str,
    ) -> Result<(String, Option<Upid>)> {
        valid_storage(node, "node")?;
        valid_storage(storage, "storage")?;

        let path = ["nodes", node, "aplinfo"];
        let appliances: Vec<Appliance> = self.get(&path, &[]).await?;
        let template = appliances
            .into_iter()
            .map(|appliance| appliance.template)
            .filter(|template| template.starts_with(prefix))
            .max()
            .ok_or_else(|| Error::Api {
                status: 404,
                message: format!("no appliance template starts with `{prefix}`"),
            })?;

        let content = StorageContent::VzTmpl;
        let volid = format!("{storage}:{}/{template}", content.dir());
        if self
            .storage_content(node, storage, Some(content))
            .await?
            .iter()
            .any(|volume| volume.volid == volid)
        {
            return Ok((volid, None));
        }

        let form = [("storage", storage.to_owned()), ("template", template)];
        let task = self.send(reqwest::Method::POST, &path, &[], &form).await?;
        Ok((volid, Some(upid_from(&task)?)))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::extract::{Form, Query};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use super::*;
    use crate::Config;

    const APLINFO: &str = "/api2/json/nodes/node-1/aplinfo";
    const CONTENT: &str = "/api2/json/nodes/node-1/storage/local/content";
    const PREFIX: &str = "debian-13-standard";
    const TEMPLATE: &str = "debian-13-standard_13.1-2_amd64.tar.zst";
    const VOLID: &str = "local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst";
    const UPID: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:download:debian-13-standard_13.1-2_amd64.tar.zst:nephos@pve!panel:";

    fn catalog(templates: &[&str]) -> Router {
        let catalog = templates
            .iter()
            .map(|template| json!({"template": template, "section": "system"}))
            .collect::<Vec<_>>();
        Router::new().route(
            APLINFO,
            get(move || async move { Json(json!({"data": catalog})) }),
        )
    }

    fn content_response(query: HashMap<String, String>, present: bool) -> Json<Value> {
        assert_eq!(query.get("content").map(String::as_str), Some("vztmpl"));
        let volumes = if present {
            json!([{"volid": VOLID}])
        } else {
            json!([])
        };
        Json(json!({"data": volumes}))
    }

    async fn client(app: Router) -> PveClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = Config::new(
            &url,
            "nephos@pve!panel",
            "00000000-1111-2222-3333-444444444444",
        )
        .unwrap();
        PveClient::new(config).unwrap()
    }

    #[tokio::test]
    async fn picks_the_newest_matching_template() {
        let app = catalog(&[
            "debian-13-standard_13.0-1_amd64.tar.zst",
            TEMPLATE,
            "ubuntu-24.04-standard_24.04-2_amd64.tar.zst",
            "debian-13-standard_13.1-1_amd64.tar.zst",
        ])
        .route(
            CONTENT,
            get(|Query(query)| async { content_response(query, true) }),
        );
        let result = client(app)
            .await
            .ensure_appliance("node-1", "local", PREFIX)
            .await
            .unwrap();
        assert_eq!(result, (VOLID.to_owned(), None));
    }

    #[tokio::test]
    async fn already_downloaded_returns_no_task() {
        let app = catalog(&[TEMPLATE]).route(
            CONTENT,
            get(|Query(query)| async { content_response(query, true) }),
        );
        let result = client(app)
            .await
            .ensure_appliance("node-1", "local", PREFIX)
            .await
            .unwrap();
        assert_eq!(result, (VOLID.to_owned(), None));
    }

    #[tokio::test]
    async fn downloads_when_missing() {
        let available = Arc::new(AtomicBool::new(false));
        let storage = Arc::clone(&available);
        let app = catalog(&[TEMPLATE])
            .route(
                CONTENT,
                get(move |Query(query)| async move {
                    content_response(query, storage.load(Ordering::Relaxed))
                }),
            )
            .route(
                APLINFO,
                post(|Form(form): Form<HashMap<String, String>>| async move {
                    assert_eq!(form.get("storage").map(String::as_str), Some("local"));
                    assert_eq!(form.get("template").map(String::as_str), Some(TEMPLATE));
                    Json(json!({"data": UPID}))
                }),
            );
        let client = client(app).await;
        let (volid, task) = client
            .ensure_appliance("node-1", "local", PREFIX)
            .await
            .unwrap();
        assert_eq!(volid, VOLID);
        assert_eq!(task.unwrap().as_str(), UPID);
        assert!(
            client
                .storage_content("node-1", "local", Some(StorageContent::VzTmpl))
                .await
                .unwrap()
                .is_empty()
        );

        // The worker publishes the volume after the POST has returned.
        available.store(true, Ordering::Relaxed);
        let retry = client
            .ensure_appliance("node-1", "local", PREFIX)
            .await
            .unwrap();
        assert_eq!(retry, (VOLID.to_owned(), None));
    }

    #[tokio::test]
    async fn no_matching_template_is_an_error() {
        let app = catalog(&["ubuntu-24.04-standard_24.04-2_amd64.tar.zst"]);
        let error = client(app)
            .await
            .ensure_appliance("node-1", "local", PREFIX)
            .await
            .unwrap_err();
        assert!(error.is_not_found());
        assert!(error.to_string().contains(PREFIX));
    }
}
