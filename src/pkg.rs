use std::time::Duration;

use serde::Deserialize;

use crate::error::Error;

const PKGS: &str = "https://raw.githubusercontent.com/vale-cli/packages/master/library.json";

#[derive(Deserialize, Debug, Clone)]
pub struct Package {
    pub name: String,
    pub description: String,
    pub homepage: String,
}

pub async fn fetch() -> Result<Vec<Package>, Error> {
    // Someone is waiting on a completion.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let resp = client.get(PKGS).send().await?.error_for_status()?;
    Ok(resp.json().await?)
}
