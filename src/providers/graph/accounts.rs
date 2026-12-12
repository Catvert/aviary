use super::{Client, GraphList, BASE};
use crate::model::{Account, AccountId, Provider};
use anyhow::Result;
use serde::Deserialize;

#[derive(Deserialize)]
struct GraphMe {
    id: String,
    #[serde(rename = "userPrincipalName")]
    user_principal_name: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    mail: Option<String>,
}

pub async fn get_me(client: &Client<'_>, tenant: &str) -> Result<Account> {
    let url = format!("{BASE}/me");
    let resp = client
        .get(&url)
        .query(&[("$select", "id,userPrincipalName,displayName,mail")])
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(crate::providers::http_error(resp, "graph /me failed").await);
    }
    let me: GraphMe = resp.json().await?;
    let upn = me
        .user_principal_name
        .clone()
        .unwrap_or_else(|| me.id.clone());
    let email = me.mail.unwrap_or_else(|| upn.clone());
    Ok(Account {
        id: AccountId(upn),
        email,
        display_name: me.display_name.unwrap_or_default(),
        tenant: tenant.to_string(),
        provider: Provider::Microsoft,
        shared_via: None,
    })
}

#[derive(Deserialize)]
struct GraphPersonName {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(rename = "scoredEmailAddresses", default)]
    scored_email_addresses: Vec<GraphPersonAddress>,
}

#[derive(Deserialize)]
struct GraphPersonAddress {
    address: Option<String>,
}

/// Checks that the signed-in user can open the shared mailbox `client` is
/// aimed at (`Client::with_mailbox`), and returns a display name for it.
///
/// The check reads the mailbox's inbox, the one folder every mailbox has: it
/// exercises exactly the delegated right the account will use. The name comes
/// from `/me/people` — reading the mailbox's own profile (`/users/{id}`)
/// would need `User.ReadBasic.All`, one more permission for a label. Failing
/// that, the address is the name.
pub async fn open_shared_mailbox(client: &Client<'_>, address: &str) -> Result<String> {
    let url = format!("{}/mailFolders/inbox", client.root());
    let resp = client.get(&url).query(&[("$select", "id")]).send().await?;
    let status = resp.status();
    if matches!(status.as_u16(), 401 | 403 | 404) {
        log::info!("shared mailbox access refused ({status})");
        anyhow::bail!(tr!("shared-mailbox-error-access", { address: address }));
    }
    if !status.is_success() {
        return Err(crate::providers::http_error(resp, "graph shared mailbox check failed").await);
    }

    let lookup = async {
        let resp = client
            .get(format!("{BASE}/me/people"))
            .query(&[
                (
                    "$search",
                    format!("\"{}\"", address.replace('"', " ")).as_str(),
                ),
                ("$top", "5"),
                ("$select", "displayName,scoredEmailAddresses"),
            ])
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let people: GraphList<GraphPersonName> = resp.json().await.ok()?;
        people.value.into_iter().find_map(|person| {
            person
                .scored_email_addresses
                .iter()
                .any(|candidate| {
                    candidate
                        .address
                        .as_deref()
                        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(address))
                })
                .then_some(person.display_name)
                .flatten()
                .filter(|name| !name.trim().is_empty())
        })
    };
    Ok(lookup.await.unwrap_or_else(|| address.to_string()))
}
