//! Recovery decisions for a backup that already has a cloud batch.
use super::*;

fn scope_removed(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    job: &settings::UploadJob,
) -> bool {
    job.initial_policy_changed(value)
        || job.scope.as_ref().is_some_and(|scope| {
            value
                .chat
                .allowed_usernames
                .get(&owner.account_id)
                .map_or_else(
                    || {
                        // An initialized source without a whitelist is an explicit
                        // empty selection, not permission to continue old uploads.
                        // Keep unknown legacy source states on the reconciliation path.
                        value
                            .runtime
                            .sources
                            .get(&owner.account_id)
                            .is_some_and(|source| {
                                source.completed
                                    && source.owner.as_ref().is_some_and(|live| {
                                        config_runtime::same_principal(live, owner)
                                    })
                            })
                    },
                    |allowed| {
                        !config_runtime::contains_all(
                            allowed.iter().map(String::as_str),
                            &scope.usernames,
                        )
                    },
                )
        })
}

pub(super) fn needs_scope_reconciliation(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    job: &settings::UploadJob,
) -> bool {
    job.batch_id.is_some()
        && !matches!(job.status.as_str(), "completed" | "cancelled")
        && upload_job_needs_reconciliation(job)
        && scope_removed(value, owner, job)
}

fn can_cancel_remote(status: Option<&str>) -> bool {
    matches!(status, Some("created" | "uploading"))
}

pub(super) async fn cancel_removed_scope(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
    job: &settings::UploadJob,
) -> Result<bool, String> {
    let Some(id) = job.batch_id else {
        return Ok(false);
    };
    if !scope_removed(&settings::load(data)?, owner, job) {
        return Ok(false);
    }

    let _identity = UPLOAD_IDENTITY_LOCK.read().await;
    let value = settings::load(data)?;
    validate_owner_state(&value, owner, token)?;
    if desktop_credentials::load(data, &owner.base_url)?.access != token {
        return Err("服务端登录状态已改变，请重新操作。".into());
    }
    let path = format!("/api/v1/chat/uploads/{id}");
    let remote = fixed_identity_get(data, &owner.base_url, token, &path).await?;
    validate_remote_owner(owner, id, &remote, job.create_key.as_deref())?;
    if !can_cancel_remote(remote["status"].as_str()) {
        // The completion request may have won the race. Only reconcile it.
        return Ok(true);
    }

    let value = settings::load(data)?;
    validate_owner_state(&value, owner, token)?;
    let live = value.upload_queue.iter().find(|item| item.id == job.id);
    if !config_runtime::same_principal(&config_runtime::local_owner(data, &value, &owner.account_id)?, owner)
        || desktop_credentials::load(data, &owner.base_url)?.access != token
        || !live.is_some_and(|live| {
            live.owner.as_ref() == Some(owner)
                && live.batch_id == Some(id)
                && live.scope == job.scope
                && live.create_key == job.create_key
                && upload_job_needs_reconciliation(live)
                && !matches!(live.status.as_str(), "completed" | "cancelled")
                && scope_removed(&value, owner, live)
        })
    {
        return Ok(true);
    }

    // Do not replay a write on an ambiguous network error. The next pass starts
    // with GET and observes whether the cancellation was committed.
    let response = http_client::strict()
        .post(format!("{}{path}/cancel", owner.base_url))
        .bearer_auth(token)
        .send_traced(data, diagnostics::Module::Upload)
        .await
        .map_err(|error| devify_network_message("取消旧备份失败", &error))?;
    if !response.status().is_success() && response.status() != reqwest::StatusCode::CONFLICT {
        return Err(devify_status_message("取消旧备份失败", response.status()));
    }
    // The caller refetches the terminal status and never advances a canceled cursor.
    Ok(true)
}

#[cfg(test)]
mod tests;
