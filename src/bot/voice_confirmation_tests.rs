use super::*;

async fn propose(source: CommandSource, config: &Arc<AppConfig>) -> anyhow::Result<i64> {
    let text = "выключи люстру";
    let execution = match source {
        CommandSource::Text => commands::execute_text(42, false, source, text, config).await?,
        CommandSource::Voice => commands::execute_voice_text(42, false, text, config).await?,
    };
    let CommandExecution::NeedsConfirmation { pending_id } = execution else {
        panic!("Critical device must require confirmation: {execution:?}");
    };
    Ok(pending_id)
}

async fn confirm(id: i64, config: &Arc<AppConfig>) -> anyhow::Result<()> {
    assert!(matches!(
        commands::confirm_pending(42, false, id, config).await?,
        CommandExecution::SavedResult { pending_id } if pending_id == id
    ));
    Ok(())
}

async fn saved_result_json(id: i64, config: &Arc<AppConfig>) -> anyhow::Result<String> {
    Ok(db::pending_commands::get_pending(id, 42, &config.db)
        .await?
        .expect("Pending command exists")
        .result_json
        .expect("Confirmation completed with a persisted result"))
}

#[tokio::test]
async fn revoked_voice_confirmation_persists_denial_while_text_still_dispatches(
) -> anyhow::Result<()> {
    let (config, ha) = setup().await?;
    db::devices::toggle_device_critical(3, &config.db).await?;
    let voice_id = propose(CommandSource::Voice, &config).await?;
    let text_id = propose(CommandSource::Text, &config).await?;
    assert!(!db::access::toggle_user_voice_access(42, &config.db).await?);
    assert!(db::access::can_control_device(42, false, 3, &config.db).await?);

    confirm(voice_id, &config).await?;
    assert_eq!(ha.state_reads.load(Ordering::SeqCst), 0);
    assert!(ha.calls.lock().unwrap().is_empty());
    let denied = saved_result_json(voice_id, &config).await?;
    assert_eq!(
        serde_json::from_str::<ActionResult>(&denied)?.outcome,
        Outcome::Failed
    );
    let receipt = router(
        Payload::Command(CommandPayload::Result { id: voice_id }),
        42,
        config.clone(),
    )
    .await?;
    assert!(receipt.text.contains("Голосовой доступ отозван"));

    confirm(text_id, &config).await?;
    assert_eq!(
        serde_json::from_str::<ActionResult>(&saved_result_json(text_id, &config).await?)?.outcome,
        Outcome::Sent
    );
    assert!(db::access::toggle_user_voice_access(42, &config.db).await?);
    confirm(voice_id, &config).await?;
    assert_eq!(saved_result_json(voice_id, &config).await?, denied);
    assert_eq!(ha.calls.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn voice_confirmation_rechecks_access_after_slow_ha_read() -> anyhow::Result<()> {
    let (config, ha) = setup().await?;
    db::devices::toggle_device_critical(3, &config.db).await?;
    let id = propose(CommandSource::Voice, &config).await?;
    ha.pause_next_read.store(true, Ordering::SeqCst);
    let request_config = config.clone();
    let request = tokio::spawn(async move { confirm(id, &request_config).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        ha.read_started.notified(),
    )
    .await?;
    assert!(!db::access::toggle_user_voice_access(42, &config.db).await?);
    ha.release_read.notify_one();
    request.await??;

    assert_eq!(ha.state_reads.load(Ordering::SeqCst), 1);
    assert!(ha.calls.lock().unwrap().is_empty());
    let receipt: ActionResult = serde_json::from_str(&saved_result_json(id, &config).await?)?;
    assert_eq!(receipt.outcome, Outcome::Failed);
    assert!(receipt.targets[0]
        .reason
        .as_deref()
        .is_some_and(|reason| reason.contains("Голосовой доступ отозван")));
    Ok(())
}

#[tokio::test]
async fn voice_revocation_preserves_dispatched_target_and_stops_remaining_targets(
) -> anyhow::Result<()> {
    let (config, ha) = setup().await?;
    second_light(&config, &ha).await?;
    let CommandExecution::NeedsConfirmation { pending_id: id } =
        commands::execute_voice_text(42, false, "выключи light.bedroom и light.second", &config)
            .await?
    else {
        panic!("Two devices must require confirmation");
    };
    ha.pause_next_write.store(true, Ordering::SeqCst);
    let request_config = config.clone();
    let request = tokio::spawn(async move { confirm(id, &request_config).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        ha.write_started.notified(),
    )
    .await?;
    assert!(!db::access::toggle_user_voice_access(42, &config.db).await?);
    confirm(id, &config).await?;
    ha.release_write.notify_one();
    request.await??;

    let saved = saved_result_json(id, &config).await?;
    let receipt: ActionResult = serde_json::from_str(&saved)?;
    assert_eq!(receipt.outcome, Outcome::Partial);
    assert_eq!(receipt.targets[0].outcome, Outcome::Sent);
    assert_eq!(receipt.targets[1].outcome, Outcome::Failed);
    confirm(id, &config).await?;
    assert_eq!(saved_result_json(id, &config).await?, saved);
    assert_eq!(ha.state_reads.load(Ordering::SeqCst), 1);
    assert_eq!(ha.calls.lock().unwrap().len(), 1);
    Ok(())
}
