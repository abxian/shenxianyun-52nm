use crate::{
    config::{Config, PrfItem, PrfOption, profiles::profiles_draft_update_item_safe},
    core::{CoreManager, handle, validate::ValidationOutcome},
    utils::help::{mask_err, mask_url},
};
use anyhow::{Result, anyhow, bail};
use clash_verge_logging::{Type, logging};
use smartstring::alias::String;

async fn defer_active_profile_update(uid: &String) -> bool {
    let verge = Config::verge().await.latest_arc();
    (verge.enable_system_proxy.unwrap_or(false) || verge.enable_tun_mode.unwrap_or(false))
        && Config::profiles().await.latest_arc().is_current_profile_index(uid)
}

async fn should_update_profile(uid: &String, ignore_auto_update: bool) -> Result<Option<(String, Option<PrfOption>)>> {
    let profiles = Config::profiles().await;
    let profiles = profiles.latest_arc();
    let item = profiles.get_item(uid)?;
    let is_remote = item.itype.as_ref().is_some_and(|s| s == "remote");

    if !is_remote {
        logging!(info, Type::Config, "[订阅更新] {uid} 不是远程订阅，跳过更新");
        Ok(None)
    } else if item.url.is_none() {
        logging!(warn, Type::Config, "Warning: [订阅更新] {uid} 缺少URL，无法更新");
        bail!("failed to get the profile item url");
    } else if !ignore_auto_update && !item.option.as_ref().and_then(|o| o.allow_auto_update).unwrap_or(true) {
        logging!(info, Type::Config, "[订阅更新] {} 禁止自动更新，跳过更新", uid);
        Ok(None)
    } else {
        logging!(
            info,
            Type::Config,
            "[订阅更新] {} 是远程订阅，URL: {}",
            uid,
            mask_url(
                item.url
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Profile URL is None"))?
            )
        );
        Ok(Some((
            item.url.clone().ok_or_else(|| anyhow::anyhow!("Profile URL is None"))?,
            item.option.clone(),
        )))
    }
}

async fn download_profile_update(
    uid: &String,
    url: &String,
    opt: Option<&PrfOption>,
    option: Option<&PrfOption>,
    is_mannual_trigger: bool,
) -> Result<(PrfItem, bool)> {
    logging!(info, Type::Config, "[订阅更新] 开始下载新的订阅内容");
    let mut merged_opt = PrfOption::merge(opt, option);
    let profiles = Config::profiles().await;
    let profiles_arc = profiles.latest_arc();
    let profile_name = profiles_arc
        .get_name_by_uid(uid)
        .cloned()
        .unwrap_or_else(|| String::from("UnKnown Profile"));

    let mut last_err;

    match PrfItem::from_url(url, None, None, merged_opt.as_ref()).await {
        Ok(item) => {
            return Ok((item, false));
        }
        Err(err) => {
            logging!(
                warn,
                Type::Config,
                "Warning: [订阅更新] 正常更新失败: {}，尝试使用Clash代理更新",
                mask_err(&err.to_string())
            );
            last_err = err;
        }
    }

    merged_opt.get_or_insert_with(PrfOption::default).self_proxy = Some(true);
    merged_opt.get_or_insert_with(PrfOption::default).with_proxy = Some(false);

    match PrfItem::from_url(url, None, None, merged_opt.as_ref()).await {
        Ok(item) => {
            drop(last_err);
            return Ok((item, true));
        }
        Err(err) => {
            logging!(
                warn,
                Type::Config,
                "Warning: [订阅更新] Clash代理更新失败: {}，尝试使用系统代理更新",
                mask_err(&err.to_string())
            );
            last_err = err;
        }
    }

    merged_opt.get_or_insert_with(PrfOption::default).self_proxy = Some(false);
    merged_opt.get_or_insert_with(PrfOption::default).with_proxy = Some(true);

    match PrfItem::from_url(url, None, None, merged_opt.as_ref()).await {
        Ok(item) => {
            drop(last_err);
            return Ok((item, true));
        }
        Err(err) => {
            logging!(
                warn,
                Type::Config,
                "Warning: [订阅更新] 系统代理更新失败: {}，所有重试均已失败",
                mask_err(&err.to_string())
            );
            last_err = err;
        }
    }

    if is_mannual_trigger {
        handle::Handle::notice_message("update_failed_even_with_clash", format!("{profile_name} - {last_err}"));
    }
    bail!("订阅下载失败，请检查网络或订阅地址后重试")
}

pub async fn update_profile(
    uid: &String,
    option: Option<&PrfOption>,
    auto_refresh: bool,
    ignore_auto_update: bool,
    is_mannual_trigger: bool,
) -> Result<()> {
    // The timer respects auto-update settings; explicit callers may apply a
    // profile immediately even while connected.
    let automatic = !ignore_auto_update;
    if automatic && defer_active_profile_update(uid).await {
        logging!(info, Type::Config, "Deferring timer update for the connected profile {uid}");
        return Ok(());
    }
    logging!(info, Type::Config, "[订阅更新] 开始更新订阅 {}", uid);
    let url_opt = should_update_profile(uid, ignore_auto_update).await?;
    let previous_profile = if url_opt.is_some() {
        let profile = Config::profiles().await.latest_arc().get_item(uid)?.clone();
        let content = profile.read_file().await?;
        Some((profile, content))
    } else {
        None
    };

    let should_refresh = match url_opt {
        Some((url, opt)) => {
            let (mut item, used_fallback) =
                download_profile_update(uid, &url, opt.as_ref(), option, is_mannual_trigger).await?;
            if automatic && defer_active_profile_update(uid).await {
                return Ok(());
            }
            if let Err(error) = profiles_draft_update_item_safe(uid, &mut item).await {
                if let Some((profile, content)) = previous_profile.as_ref()
                    && let Err(restore_error) = restore_profile_update(uid, profile, content).await
                {
                    return Err(anyhow!("{error}; 更新前订阅恢复失败: {restore_error}"));
                }
                return Err(error);
            }
            logging!(info, Type::Config, "[订阅更新] 更新订阅配置成功");
            if used_fallback {
                let profile_name = previous_profile
                    .as_ref()
                    .and_then(|(profile, _)| profile.name.clone())
                    .unwrap_or_else(|| String::from("UnKnown Profile"));
                handle::Handle::notice_message("update_with_clash_proxy", profile_name);
            }
            auto_refresh && Config::profiles().await.latest_arc().is_current_profile_index(uid)
        }
        None => auto_refresh,
    };

    if should_refresh && (!automatic || !defer_active_profile_update(uid).await) {
        logging!(info, Type::Config, "[订阅更新] 更新内核配置");
        apply_profile_update(uid, previous_profile.as_ref(), is_mannual_trigger).await?;
    }

    Ok(())
}

async fn apply_profile_update(
    uid: &String,
    previous_profile: Option<&(PrfItem, String)>,
    notify_failure: bool,
) -> Result<()> {
    let error = match CoreManager::global().update_config_forced().await {
        Ok(outcome) if outcome.is_valid() => {
            logging!(info, Type::Config, "[订阅更新] 更新成功");
            handle::Handle::refresh_clash();
            return Ok(());
        }
        Ok(outcome) => anyhow!("{}", outcome),
        Err(error) => error,
    };
    logging!(error, Type::Config, "[订阅更新] 更新失败: {}", error);
    if notify_failure {
        handle::Handle::notice_message("update_failed", error.to_string());
    }
    if let Some((profile, content)) = previous_profile
        && let Err(restore_error) = restore_profile_update(uid, profile, content).await
    {
        return Err(anyhow!("{error}; 更新前订阅恢复失败: {restore_error}"));
    }
    Err(error)
}

async fn restore_profile_update(uid: &String, profile: &PrfItem, content: &String) -> Result<()> {
    let mut restore_item = profile.clone();
    restore_item.file_data = Some(content.clone());
    profiles_draft_update_item_safe(uid, &mut restore_item).await?;
    let is_current = Config::profiles().await.latest_arc().is_current_profile_index(uid);
    if is_current {
        let outcome = CoreManager::global().update_config_forced().await?;
        if !outcome.is_valid() {
            bail!("恢复更新前订阅后重新应用失败: {outcome}");
        }
        handle::Handle::refresh_clash();
    }
    Ok(())
}

/// 增强配置
pub async fn enhance_profiles() -> Result<ValidationOutcome> {
    CoreManager::global().update_config_forced().await
}
