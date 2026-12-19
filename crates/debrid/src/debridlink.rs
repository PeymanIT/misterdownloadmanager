//! Debrid-Link API v2: account validation, host discovery and direct links.

use serde::Deserialize;
use url::Url;

use crate::{AccountInfo, Fault, Http, ServiceFault, ServiceKind, Unlocked};
use std::time::Duration;

async fn call<T: serde::de::DeserializeOwned>(
    http: &Http,
    request: reqwest::RequestBuilder,
) -> Result<T, Fault> {
    #[derive(Deserialize)]
    struct Reply {
        success: bool,
        value: Option<serde_json::Value>,
        error: Option<String>,
    }
    let (status, body, retry) = http.send(ServiceKind::DebridLink, request).await?;
    let unreadable = || Fault::Service(ServiceFault::Other("Invalid Debrid-Link response".into()));
    match status {
        401 => return Err(Fault::Service(ServiceFault::SignIn)),
        429 => {
            return Err(Fault::Service(ServiceFault::TooManyRequests(
                retry.map(Duration::from_secs),
            )));
        }
        500.. => return Err(Fault::Service(ServiceFault::ServiceDown)),
        _ => {}
    }
    let reply: Reply = serde_json::from_slice(&body).map_err(|_| unreadable())?;
    if reply.success && (200..300).contains(&status) {
        return serde_json::from_value(reply.value.ok_or_else(unreadable)?)
            .map_err(|_| unreadable());
    }
    let code = reply.error.as_deref().unwrap_or("unknown error");
    Err(Fault::Service(match code {
        "badToken" | "authError" | "expiredToken" => ServiceFault::SignIn,
        "notDebrid" | "hostNotSupported" => return Err(Fault::Unsupported),
        "maxLink" | "maxData" => ServiceFault::LimitReached,
        "fileNotFound" => ServiceFault::FileUnavailable,
        "hostDown" => ServiceFault::HostDown,
        _ => ServiceFault::Other(format!("Debrid-Link: {code}")),
    }))
}

pub(crate) async fn account(http: &Http, key: &str) -> Result<AccountInfo, Fault> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Account {
        username: String,
        account_type: u8,
        premium_left: u64,
    }
    let url = http.services.dl.join("account/infos").expect("relative");
    let account: Account = call(http, http.get(&url).bearer_auth(key)).await?;
    Ok(AccountInfo {
        user: account.username,
        premium: Some(matches!(account.account_type, 1 | 2)),
        premium_left: (account.account_type == 1 && account.premium_left > 0)
            .then(|| Duration::from_secs(account.premium_left)),
    })
}

pub(crate) async fn domains(http: &Http) -> Result<Vec<String>, Fault> {
    #[derive(Deserialize)]
    struct Host {
        status: i32,
        #[serde(default)]
        domains: Vec<String>,
    }
    let url = http.services.dl.join("downloader/hosts").expect("relative");
    let hosts: Vec<Host> = call(http, http.get(&url)).await?;
    Ok(hosts
        .into_iter()
        .filter(|host| host.status >= 1)
        .flat_map(|host| host.domains)
        .collect())
}

pub(crate) async fn direct(http: &Http, key: &str, link: &Url) -> Result<Option<Unlocked>, Fault> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Link {
        download_url: Option<Url>,
        name: Option<String>,
        chunk: Option<u32>,
        #[serde(default)]
        is_processing: bool,
    }
    let url = http.services.dl.join("downloader/add").expect("relative");
    let entry: Link = match call(
        http,
        http.post_form(&url, &[("url", link.as_str())])
            .bearer_auth(key),
    )
    .await
    {
        Err(Fault::Unsupported) => return Ok(None),
        result => result?,
    };
    if entry.is_processing {
        return Err(Fault::Service(ServiceFault::Other(
            "Debrid-Link is still processing this file".into(),
        )));
    }
    let url = entry
        .download_url
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or_else(|| {
            Fault::Service(ServiceFault::Other(
                "Debrid-Link gave no file for this link".into(),
            ))
        })?;
    Ok(Some(Unlocked {
        url,
        file_name: entry.name.filter(|name| !name.trim().is_empty()),
        // Debrid-Link documents this size as an estimate. Read it from the file server.
        size: None,
        max_connections: entry.chunk.filter(|chunk| *chunk > 0),
        headers: Default::default(),
    }))
}
