//! Read capacity information from an authenticated Core.

use crate::protocol::host_capacity::HostCapacity;
use anyhow::{Context, Result};

use crate::client::RemoteServerClient;

impl RemoteServerClient {
    pub async fn host_capacity(&self, workspace: Option<&str>) -> Result<HostCapacity> {
        let mut url = self.endpoint(&["v2", "host-capacity"])?;
        if let Some(workspace) = workspace {
            url.query_pairs_mut().append_pair("workspace", workspace);
        }
        self.get_json(self.http.get(url))
            .await
            .context("read capacity on the Vanora host")
    }
}
