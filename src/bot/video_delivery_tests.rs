use super::*;
use crate::core::cameras::TemporaryMedia;
use serde_json::{json, Value};
use std::path::Path;

fn message(id: i32) -> Value {
    json!({"ok":true,"result":{"message_id":id,"date":1_700_000_000,"chat":{"id":42,"type":"private"},"text":"ok"}})
}

async fn camera_config(timeout: u64) -> Result<Arc<AppConfig>> {
    let mut config = crate::test_support::config().await;
    Arc::get_mut(&mut config)
        .unwrap()
        .delete_notification_messages_timeout_s = timeout;
    db::add_user(42, &config.db).await?;
    db::rooms::sync_rooms_from_ha("test", "Test", &config.db).await?;
    sqlx::query("INSERT INTO cameras(id,key,name,room_id,stream_url) VALUES(1,'test','Test',1,'rtsp://unused.invalid')").execute(&config.db).await?;
    Ok(config)
}

async fn archive_fixture(config: &AppConfig, root: &Path, total: i64, present: i64) -> Result<i64> {
    let rule = sqlx::query("INSERT INTO camera_recording_rules(name,camera_id) VALUES('Test',1)")
        .execute(&config.db)
        .await?
        .last_insert_rowid();
    let session = sqlx::query("INSERT INTO camera_recording_sessions(event_group_id,rule_id,camera_id,trigger_summary,status,first_event_at,last_event_at,stop_after_at,expires_at) VALUES('video-test',?,1,'Test','ready',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,datetime('now','+1 day'))").bind(rule).execute(&config.db).await?.last_insert_rowid();
    for index in 0..total {
        let path = format!("{index}.mp4");
        if index < present {
            std::fs::write(root.join(&path), b"test video")?;
            std::fs::write(
                root.join(format!("{index}.preview.jpg")),
                crate::bot::utils::UI_PLACEHOLDER_BYTES,
            )?;
        }
        let segment = sqlx::query("INSERT INTO camera_recording_segments(session_id,camera_id,segment_index,file_path,duration_s,status,expires_at) VALUES(?,1,?,?,10,'ready',datetime('now','+1 day'))")
            .bind(session).bind(index).bind(&path).execute(&config.db).await?.last_insert_rowid();
        db::camera_recording_segments::register_paths(segment, &[path], &config.db).await?;
    }
    Ok(session)
}

#[tokio::test]
async fn delivered_videos_each_expire_using_the_existing_message_timeout() -> Result<()> {
    let config = camera_config(1).await?;
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, message(701)), (200, message(702)),
        (200, json!({"ok":true,"result":true})),
        (400, json!({"ok":false,"error_code":400,"description":"Bad Request: message to delete not found"})),
    ]).await?;
    let delivered_after = tokio::time::Instant::now();
    let first = TemporaryMedia::from_bytes_for_test(&[1; 1024]).await?;
    let second = TemporaryMedia::from_bytes_for_test(&[2; 1024]).await?;
    assert!(send_manual_camera_video(&bot, ChatId(42), first, "One", 10, &access).await?);
    assert!(send_manual_camera_video(&bot, ChatId(42), second, "Two", 10, &access).await?);
    assert!(!server.is_finished(), "Deletion must not be immediate");
    let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
    assert!(delivered_after.elapsed() >= StdDuration::from_secs(1));
    assert_eq!(requests.len(), 4);
    assert!(requests[..2].iter().all(|r| r["method"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("sendvideo")));
    let mut ids = requests[2..]
        .iter()
        .map(|r| {
            assert!(r["method"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("deletemessage"));
            assert_eq!(r["chat_id"], 42);
            r["message_id"].as_i64().unwrap()
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![701, 702],
        "Only delivered video message IDs are deleted"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_manual_upload_releases_its_owned_source() -> Result<()> {
    let config = camera_config(0).await?;
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let media = TemporaryMedia::from_bytes_for_test(&[3; 1024]).await?;
    let path = media.path();
    let started = Arc::new(tokio::sync::Notify::new());
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_responses(
        vec![(200, message(701))],
        Some((started.clone(), Arc::new(tokio::sync::Notify::new()))),
    )
    .await?;
    let upload = tokio::spawn(async move {
        send_manual_camera_video(&bot, ChatId(42), media, "Manual", 10, &access).await
    });
    tokio::time::timeout(StdDuration::from_secs(5), started.notified()).await?;
    assert!(path.exists());
    upload.abort();
    assert!(upload.await.unwrap_err().is_cancelled());
    assert!(!path.exists());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn zero_timeout_and_failed_or_unknown_video_upload_do_not_schedule_deletion_or_retry(
) -> Result<()> {
    for (timeout, response, expected) in [
        (0, message(701), "sent"),
        (
            1,
            json!({"ok":false,"error_code":400,"description":"Bad Request: wrong file identifier/HTTP URL specified"}),
            "failed",
        ),
        (1, json!({"ok":true,"result":true}), "uncertain"),
    ] {
        let config = camera_config(timeout).await?;
        let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        let (bot, mut server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
            (200, response),
            (200, json!({"ok":true,"result":true})),
        ])
        .await?;
        let media = TemporaryMedia::from_bytes_for_test(&[1; 1024]).await?;
        let result = send_manual_camera_video(&bot, ChatId(42), media, "Test", 10, &access).await;
        match expected {
            "sent" => assert!(result?),
            "uncertain" => assert!(result.unwrap_err().is::<UploadUncertain>()),
            _ => assert!(result.is_err()),
        }
        let extra_request = tokio::time::timeout(StdDuration::from_millis(1200), &mut server).await;
        server.abort();
        assert!(
            extra_request.is_err(),
            "No delete or automatic retry follows {expected}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn archive_delivery_reports_partial_success_and_keeps_source_files() -> Result<()> {
    let mut config = camera_config(0).await?;
    let suffix: String = sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
        .fetch_one(&config.db)
        .await?;
    let root = std::env::temp_dir().join(format!("ha-video-receipt-{suffix}"));
    std::fs::create_dir_all(&root)?;
    Arc::get_mut(&mut config)
        .unwrap()
        .camera_recording_storage_root = root.to_string_lossy().into();
    let session = archive_fixture(&config, &root, 3, 2).await?;
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, message(700)),
        (200, message(701)),
        (
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: failed to deliver notice"}),
        ),
    ])
    .await?;
    let outcome = send_recording_all(&bot, ChatId(42), session, &access).await?;
    assert_eq!(
        outcome,
        VideoOutcome {
            sent: 2,
            failed: 1,
            ..Default::default()
        }
    );
    let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("sendvideo"))
            .count(),
        2
    );
    assert!(requests[2]["method"]
        .as_str()
        .unwrap()
        .contains("SendMessage"));
    assert!(root.join("0.mp4").exists());
    assert!(root.join("1.mp4").exists());
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test]
async fn failed_recording_compression_reports_a_localized_notice_without_paths() -> Result<()> {
    let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
    let config = camera_config(0).await?;
    for (lang, expected) in [
        (crate::i18n::Language::Ru, "Не удалось подготовить запись"),
        (crate::i18n::Language::En, "Could not prepare the recording"),
    ] {
        db::set_user_language(42, lang, &config.db).await?;
        let owner = crate::core::cameras::TemporaryMedia::new()?;
        let path = owner.path();
        std::fs::File::create(&path)?.set_len(TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES + 1)?;
        let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        let (bot, server) =
            crate::bot::router::control_tests::mock_telegram_edits(vec![(200, message(701))])
                .await?;
        assert!(
            !send_camera_video_file(
                &bot,
                ChatId(42),
                VideoSource::Temporary(owner),
                "Recording",
                None,
                &access
            )
            .await?
        );
        let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
        assert!(requests[0]["method"]
            .as_str()
            .unwrap()
            .contains("SendMessage"));
        let notice = requests[0]["text"].as_str().unwrap();
        assert!(notice.starts_with(expected), "{notice}");
        assert!(!notice.contains(path.to_string_lossy().as_ref()));
        assert!(!notice.contains(".mp4"));
    }
    Ok(())
}

#[tokio::test]
async fn archive_video_stays_on_disk_until_telegram_request_finishes() -> Result<()> {
    let storage = crate::core::cameras::TemporaryMedia::new()?;
    let root = storage.path().parent().unwrap().to_path_buf();
    let mut config = camera_config(0).await?;
    Arc::get_mut(&mut config)
        .unwrap()
        .camera_recording_storage_root = root.to_string_lossy().into_owned();
    let session = archive_fixture(&config, &root, 1, 1).await?;
    let segment =
        db::camera_recording_segments::list_ready_segments(session, &config.db).await?[0].id;
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_responses(
        vec![(200, message(701))],
        Some((started.clone(), release.clone())),
    )
    .await?;
    let delivery = send_recording_segment(&bot, ChatId(42), session, segment, &access);
    tokio::pin!(delivery);
    tokio::select! {
        outcome = &mut delivery => panic!("Delivery finished before Telegram reply: {outcome:?}"),
        result = tokio::time::timeout(StdDuration::from_secs(5), started.notified()) => { result?; }
    }

    assert!(
        !crate::core::camera_recording::delete_recording_session_files_if_unpinned(
            &config, session,
        )
        .await?
    );
    assert!(root.join("0.mp4").exists());
    release.notify_one();
    assert_eq!(delivery.await?, VideoOutcome::sent());
    let requests = server.await??;
    assert!(requests[0]["method"]
        .as_str()
        .unwrap()
        .contains("SendVideo"));
    tokio::time::timeout(StdDuration::from_secs(2), async {
        while !crate::core::camera_recording::retry_pending_recording_deletes(&config).await? {
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(!root.join("0.mp4").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn archive_delivery_accepts_regular_parts_and_rejects_redirected_files() -> Result<()> {
    use std::os::unix::fs::symlink;

    let storage = crate::core::cameras::TemporaryMedia::new()?;
    let sandbox = storage.path().parent().unwrap().to_path_buf();
    let root = sandbox.join("archive");
    let other = sandbox.join("fixture");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&other)?;
    std::fs::write(other.join("piece.mp4"), b"unregistered fixture")?;
    std::fs::write(
        other.join("piece.preview.jpg"),
        crate::bot::utils::UI_PLACEHOLDER_BYTES,
    )?;
    symlink(other.join("piece.mp4"), root.join("1.mp4"))?;
    symlink(&other, root.join("redirected"))?;
    symlink(other.join("piece.preview.jpg"), root.join("1.preview.jpg"))?;

    let mut config = camera_config(0).await?;
    Arc::get_mut(&mut config)
        .unwrap()
        .camera_recording_storage_root = root.to_string_lossy().into_owned();
    let session = archive_fixture(&config, &root, 2, 1).await?;
    assert!(
        crate::core::camera_recording::recording_file_info(&config, "redirected/piece.mp4")
            .await
            .is_err()
    );
    assert!(
        crate::core::camera_recording::cached_recording_preview(&config, "1.mp4")
            .await
            .is_err()
    );
    let segments = db::camera_recording_segments::list_ready_segments(session, &config.db).await?;
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, message(701)),
        (200, message(702)),
        (200, message(703)),
    ])
    .await?;
    assert_eq!(
        send_recording_segment(&bot, ChatId(42), session, segments[1].id, &access).await?,
        VideoOutcome::reported_failure(),
    );
    let outcome = send_recording_all(&bot, ChatId(42), session, &access).await?;
    assert_eq!((outcome.sent, outcome.failed), (1, 1));
    let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
    let methods: Vec<_> = requests
        .iter()
        .map(|request| request["method"].as_str().unwrap())
        .collect();
    assert!(methods[0].contains("SendMessage"));
    assert!(methods[1].contains("SendVideo"));
    assert!(methods[2].contains("SendMessage"));
    Ok(())
}

#[tokio::test]
async fn batch_upload_holds_all_parts_through_expiry_and_rechecks_access() -> Result<()> {
    for revoke in [false, true] {
        let storage = crate::core::cameras::TemporaryMedia::new()?;
        let root = storage.path().parent().unwrap().to_path_buf();
        let mut config = camera_config(0).await?;
        Arc::get_mut(&mut config)
            .unwrap()
            .camera_recording_storage_root = root.to_string_lossy().into_owned();
        let session = archive_fixture(&config, &root, 2, 2).await?;
        let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut responses = vec![(200, message(701))];
        if !revoke {
            responses.push((200, message(702)));
        }
        let (bot, server) = crate::bot::router::control_tests::mock_telegram_responses(
            responses,
            Some((started.clone(), release.clone())),
        )
        .await?;
        let delivery = send_recording_all(&bot, ChatId(42), session, &access);
        tokio::pin!(delivery);
        tokio::select! {
            outcome = &mut delivery => panic!("Delivery finished before Telegram reply: {outcome:?}"),
            result = tokio::time::timeout(StdDuration::from_secs(5), started.notified()) => { result?; }
        }

        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM recording_session_readers WHERE session_id=?"
            )
            .bind(session)
            .fetch_one(&config.db)
            .await?,
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM recording_readers")
                .fetch_one(&config.db)
                .await?,
            0
        );
        sqlx::query(
            "UPDATE camera_recording_sessions SET expires_at=datetime('now','-1 day') WHERE id=?",
        )
        .bind(session)
        .execute(&config.db)
        .await?;
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        assert!(
            db::camera_recording_sessions::get_session(session, &config.db)
                .await?
                .is_none()
        );
        assert!(root.join("0.mp4").exists());
        assert!(root.join("1.mp4").exists());
        assert!(
            crate::core::camera_recording::ArchiveReadBatch::begin(&config.db, 1, session)
                .await?
                .is_none()
        );

        if revoke {
            db::access::set_room_access(42, 1, false, false, &config.db).await?;
        }
        release.notify_one();
        let outcome = delivery.await?;
        let requests = server.await??;
        assert_eq!(outcome.sent, if revoke { 1 } else { 2 });
        assert_eq!(outcome.failed, usize::from(revoke));
        assert!(!outcome.uncertain);
        assert_eq!(requests.len(), outcome.sent);
        assert!(requests
            .iter()
            .all(|request| request["method"].as_str().unwrap().contains("SendVideo")));

        tokio::time::timeout(StdDuration::from_secs(2), async {
            while !crate::core::camera_recording::retry_pending_recording_deletes(&config).await? {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(!root.join("0.mp4").exists());
        assert!(!root.join("1.mp4").exists());
    }
    Ok(())
}

#[tokio::test]
async fn one_free_slot_rejects_archive_callback_before_any_upload() -> Result<()> {
    let storage_root = crate::core::cameras::TemporaryMedia::new()?;
    let root = storage_root.path().parent().unwrap().to_path_buf();
    let mut config = camera_config(0).await?;
    Arc::get_mut(&mut config)
        .unwrap()
        .camera_recording_storage_root = root.to_string_lossy().into_owned();
    let session = archive_fixture(&config, &root, 2, 2).await?;
    let user = 42;
    let chat = ChatId(42);
    let generation = db::admission_generation(user, &config.db).await?.unwrap();
    let target = VideoTarget::All { camera: 1, session };
    let route = Payload::Camera(CameraPayload::RecordingSession { camera: 1, session });
    let action = Payload::Camera(CameraPayload::SendRecordingAll { camera: 1, session });
    crate::core::update_user_state_with_mode(
        &config,
        user,
        7,
        &route.to_string(),
        UiMessageMode::Photo,
    )
    .await;
    let update = json!({"update_id":501,"callback_query":{
        "id":"archive-one-free","from":{"id":42,"is_bot":false,"first_name":"Viewer"},
        "chat_instance":"private","data":action.to_string(),
        "message":{"message_id":7,"date":1,"chat":{"id":42,"type":"private"},"text":"Archive"}
    }});
    let storage = InMemStorage::new();
    let deadline = StdDuration::from_secs(5);
    let ack = (200, json!({"ok":true,"result":true}));

    db::user::with_test_admission_capacity(2, async {
        let held = db::user::reserve_admission_task().unwrap();
        let original_view = config.begin_view_update(user);
        let ack_started = Arc::new(tokio::sync::Notify::new());
        let release_ack = Arc::new(tokio::sync::Notify::new());
        let (bot, server) = crate::bot::router::control_tests::mock_telegram_responses(
            vec![ack.clone(), ack.clone()],
            Some((ack_started.clone(), release_ack.clone())),
        ).await?;
        let rejected = crate::bot::published_form_tests::dispatch(&config, &bot, &storage, update.clone());
        tokio::pin!(rejected);
        tokio::select! {
            started = tokio::time::timeout(deadline, ack_started.notified()) => { started?; }
            result = &mut rejected => anyhow::bail!("Archive callback ended before Busy was sent: {:?}", result?),
        }
        // The rejected pair must release its first slot even while Telegram is
        // still holding the Busy response. The other slot remains reserved.
        tokio::time::timeout(deadline, async {
            loop {
                if db::user::reserve_admission_task().is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }).await?;
        assert!(Arc::ptr_eq(&config.view_updates.get(&user).unwrap(), &original_view));
        assert!(!config.is_recording_send_in_progress(user, session));
        assert!(!config.html_ui.media.blocks(user, &generation, &target));
        let claimed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM telegram_callback_claims WHERE callback_id='archive-one-free')",
        ).fetch_one(&config.db).await?;
        assert!(!claimed);

        release_ack.notify_one();
        assert!(tokio::time::timeout(deadline, rejected).await??);
        drop(held);
        tokio::time::timeout(deadline, db::user::wait_admission_tasks()).await?;
        // The sentinel must be the second request. No rejected media upload
        // or UI update may consume its response.
        tokio::time::timeout(deadline, bot.delete_message(chat, MessageId(999))).await??;
        let calls = tokio::time::timeout(deadline, server).await???;
        assert!(calls[0]["method"].as_str().unwrap().contains("AnswerCallbackQuery"));
        assert_eq!(calls[0]["text"], crate::i18n::t(config.default_language, "control.busy"));
        assert!(calls[1]["method"].as_str().unwrap().contains("DeleteMessage"));
        assert!(!original_view.is_cancelled());

        let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
            ack,
            (200, message(701)),
            (200, message(702)),
            (200, message(7)),
            (200, message(703)),
            (200, message(7)),
        ]).await?;
        assert!(tokio::time::timeout(
            deadline,
            crate::bot::published_form_tests::dispatch(&config, &bot, &storage, update),
        )
        .await??);
        let calls = tokio::time::timeout(deadline, server).await???;
        tokio::time::timeout(deadline, db::user::wait_admission_tasks()).await?;
        let methods: Vec<_> = calls.iter().map(|call| call["method"].as_str().unwrap()).collect();
        assert!(methods[0].contains("AnswerCallbackQuery"));
        assert_eq!(methods.iter().filter(|method| method.contains("SendVideo")).count(), 2);
        let render = methods.iter().position(|method| method.contains("EditMessageMedia")).unwrap();
        let receipt = methods.iter().position(|method| method.contains("SendMessage")).unwrap();
        assert!(render < receipt);
        assert!(calls[receipt]["text"].as_str().unwrap().contains("Видео отправлено: 2"));
        assert!(original_view.is_cancelled());
        assert!(!config.is_recording_send_in_progress(user, session));
        Ok::<(), anyhow::Error>(())
    }).await
}

#[tokio::test]
async fn classic_archive_upload_reports_success_and_failure_and_refreshes_once() -> Result<()> {
    use crate::i18n::Language;

    for (lang, mut responses, notice) in [
        (
            Language::Ru,
            vec![(200, message(701)), (200, message(702))],
            "Видео отправлено: 2",
        ),
        (
            Language::En,
            vec![(
                400,
                json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: wrong file identifier/HTTP URL specified"
                }),
            )],
            "Video could not be sent. You can retry.",
        ),
    ] {
        let storage = crate::core::cameras::TemporaryMedia::new()?;
        let root = storage.path().parent().unwrap().to_path_buf();
        let mut config = camera_config(0).await?;
        Arc::get_mut(&mut config)
            .unwrap()
            .camera_recording_storage_root = root.to_string_lossy().into_owned();
        db::set_user_language(42, lang, &config.db).await?;
        let session = archive_fixture(&config, &root, 2, 2).await?;
        let route = Payload::Camera(CameraPayload::RecordingSession { camera: 1, session });
        crate::core::update_user_state_with_mode(
            &config,
            42,
            7,
            &route.to_string(),
            UiMessageMode::Photo,
        )
        .await;
        let uploads = responses.len();
        responses.extend([
            (200, message(703)),
            (200, message(7)),
            (200, json!({"ok":true,"result":true})),
        ]);
        let (bot, mut server) =
            crate::bot::router::control_tests::mock_telegram_edits(responses).await?;
        spawn_video_delivery(
            ChatId(42),
            42,
            VideoTarget::All { camera: 1, session },
            config.clone(),
            VideoReceipt {
                bot: bot.clone(),
                widget: false,
                rendered: None,
            },
        )
        .await?;

        // Retain the last fake response for a probe. Any extra camera request
        // would consume it and finish the server before the probe can be sent.
        assert!(
            tokio::time::timeout(StdDuration::from_millis(1300), &mut server)
                .await
                .is_err()
        );
        bot.delete_message(ChatId(42), MessageId(999)).await?;
        let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
        let method = |index: usize| requests[index]["method"].as_str().unwrap();
        assert!((0..uploads).all(|i| method(i).contains("SendVideo")));
        assert!(method(uploads).contains("SendMessage"));
        assert_eq!(requests[uploads]["text"], notice);
        assert!(method(uploads + 1).contains("EditMessageMedia"));
        let send_all = Payload::Camera(CameraPayload::SendRecordingAll { camera: 1, session });
        assert!(requests[uploads + 1]["multipart"]
            .as_str()
            .unwrap()
            .contains(&send_all.to_string()));
        assert!(method(uploads + 2).contains("DeleteMessage"));
        assert!(!config.is_recording_send_in_progress(42, session));
        assert_eq!(config.runtime_status.read().await.ui_refresh_queued, 0);
    }
    Ok(())
}

#[tokio::test]
async fn classic_video_keeps_detailed_error_without_a_second_chat_receipt() -> Result<()> {
    let config = camera_config(0).await?;
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, message(701)),
        (200, json!({"ok":true,"result":true})),
    ])
    .await?;
    let operation = config
        .html_ui
        .media
        .begin(
            &config,
            42,
            &access.generation,
            VideoTarget::Segment {
                camera: 1,
                session: 7,
                segment: 9,
            },
            VideoReceipt {
                bot: bot.clone(),
                widget: false,
                rendered: None,
            },
        )
        .unwrap();
    let outcome = send_recording_segment(&bot, ChatId(42), 7, 9, &access).await?;
    assert_eq!(outcome, VideoOutcome::reported_failure());
    operation.complete(outcome).await;
    bot.delete_message(ChatId(42), MessageId(999)).await?;
    let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
    assert_eq!(requests[0]["text"], "Файл записи не найден.");
    assert!(requests[1]["method"]
        .as_str()
        .unwrap()
        .contains("DeleteMessage"));
    Ok(())
}

#[tokio::test]
async fn manual_archive_preserves_original_after_chat_expiry_and_obeys_retention() -> Result<()> {
    let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
    let storage = crate::core::cameras::TemporaryMedia::new()?;
    let root = storage.path().parent().unwrap().to_path_buf();
    let mut config = camera_config(1).await?;
    Arc::get_mut(&mut config)
        .unwrap()
        .camera_recording_storage_root = root.to_string_lossy().into();
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    assert!(!db::cameras::archives_manual_clips(1, &config.db).await?);
    db::cameras::set_manual_clip_archive(1, 1, true, &config.db).await?;
    db::settings::set_i64(
        db::settings::CAMERA_RECORDING_DEFAULT_RETENTION_DAYS,
        7,
        &config.db,
    )
    .await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
        (200, message(801)),
        (200, json!({"ok":true,"result":true})),
    ])
    .await?;
    let media = TemporaryMedia::new()?;
    let original = media.path();
    let now = Utc::now();
    crate::core::camera_pre_roll::prepared_history_for_test(now, 5)?
        .write_archive_to_file(1, 5, now, now, original.clone())
        .await?;
    let bytes = tokio::fs::read(&original).await?;
    assert!(send_manual_camera_video(&bot, ChatId(42), media, "Manual", 15, &access).await?);
    assert!(!original.exists());
    let calls = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
    assert!(calls[0]["multipart"]
        .as_str()
        .unwrap()
        .contains("Сохранено в архив"));
    assert!(calls[1]["method"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("deletemessage"));
    let sessions = db::camera_recording_sessions::list_camera_sessions(1, 20, &config.db).await?;
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(session.rule_id, None);
    assert_eq!(session.status, "ready");
    assert!(
        session.notification_sent_at.is_some(),
        "No automation notifications for a manual clip"
    );
    assert!(session.expires_at > Utc::now() + chrono::Duration::days(6));
    assert!(session.expires_at <= Utc::now() + chrono::Duration::days(7));
    let segments =
        db::camera_recording_segments::list_ready_segments(session.id, &config.db).await?;
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].duration_s, 15);
    assert_eq!(segments[0].expires_at, session.expires_at);
    let path = root.join(segments[0].file_path.as_ref().unwrap());
    assert_eq!(
        std::fs::read(&path)?,
        bytes,
        "Chat expiry leaves the archived original intact"
    );
    assert_eq!(
        db::camera_recording_segments::sum_ready_size_bytes(&config.db).await?,
        i64::try_from(bytes.len())?
    );
    db::cameras::set_manual_clip_archive(1, 1, false, &config.db).await?;
    assert!(
        path.exists(),
        "Disabling saves does not delete existing recordings"
    );
    sqlx::query(
        "UPDATE camera_recording_sessions SET expires_at=datetime('now','-1 day') WHERE id=?",
    )
    .bind(session.id)
    .execute(&config.db)
    .await?;
    assert_eq!(
        db::camera_recording_sessions::expired_session_ids(&config.db)
            .await?
            .len(),
        1
    );
    assert!(
        crate::core::camera_recording::delete_recording_session_files(&config, session.id).await?
    );
    assert!(!path.exists());
    assert!(
        db::camera_recording_sessions::get_session(session.id, &config.db)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn manual_archive_off_and_storage_failure_do_not_prevent_delivery() -> Result<()> {
    for enabled in [false, true] {
        let storage = crate::core::cameras::TemporaryMedia::new()?;
        std::fs::write(storage.path(), b"not a directory")?;
        let mut config = camera_config(0).await?;
        Arc::get_mut(&mut config)
            .unwrap()
            .camera_recording_storage_root = storage.path().to_string_lossy().into();
        db::cameras::set_manual_clip_archive(1, 1, enabled, &config.db).await?;
        let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        let (bot, server) =
            crate::bot::router::control_tests::mock_telegram_edits(vec![(200, message(802))])
                .await?;
        let media = TemporaryMedia::from_bytes_for_test(&[1; 1024]).await?;
        assert!(send_manual_camera_video(&bot, ChatId(42), media, "Manual", 10, &access).await?);
        let calls = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]["multipart"]
                .as_str()
                .unwrap()
                .contains("Не удалось сохранить"),
            enabled
        );
        let sessions =
            db::camera_recording_sessions::list_camera_sessions(1, 20, &config.db).await?;
        assert_eq!(sessions.len(), usize::from(enabled));
        if enabled {
            assert_eq!(sessions[0].status, "failed");
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM recording_writers")
                .fetch_one(&config.db)
                .await?,
            0
        );
    }
    Ok(())
}

#[tokio::test]
async fn manual_archive_survives_upload_failure_and_is_independent_of_automatic_recording(
) -> Result<()> {
    let storage = crate::core::cameras::TemporaryMedia::new()?;
    let root = storage.path().parent().unwrap().to_path_buf();
    let mut config = camera_config(0).await?;
    Arc::get_mut(&mut config)
        .unwrap()
        .camera_recording_storage_root = root.to_string_lossy().into();
    db::cameras::set_manual_clip_archive(1, 1, true, &config.db).await?;
    let rule = sqlx::query("INSERT INTO camera_recording_rules(name,camera_id) VALUES('Auto',1)")
        .execute(&config.db)
        .await?
        .last_insert_rowid();
    let rule = db::camera_recording_rules::get_rule(rule, &config.db)
        .await?
        .unwrap();
    let importing = db::camera_recording_sessions::create_manual_session(1, 42, 10, 7, &config.db)
        .await?
        .unwrap();
    let db::camera_recording_sessions::SessionAction::Created(automatic) =
        db::camera_recording_sessions::start_or_extend_session(
            &rule,
            "event",
            "event",
            Utc::now(),
            &config.db,
        )
        .await?
    else {
        panic!("Manual import must not absorb an event");
    };
    assert_ne!(importing, automatic);
    assert_eq!(
        db::camera_recording_sessions::get_active_camera_session(1, &config.db)
            .await?
            .unwrap()
            .id,
        automatic
    );
    let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
    let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![(
        400,
        json!({"ok":false,"error_code":400,"description":"Bad Request: upload failed"}),
    )])
    .await?;
    let media = TemporaryMedia::from_bytes_for_test(&[2; 1024]).await?;
    assert!(
        send_manual_camera_video(&bot, ChatId(42), media, "Manual", 10, &access)
            .await
            .is_err()
    );
    let _ = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
    let ready = db::camera_recording_sessions::list_camera_sessions_filtered(
        1,
        db::camera_recording_sessions::RecordingArchiveFilter::Ready,
        20,
        0,
        &config.db,
    )
    .await?;
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].rule_id, None);
    let segments =
        db::camera_recording_segments::list_ready_segments(ready[0].id, &config.db).await?;
    assert_eq!(
        std::fs::read(root.join(segments[0].file_path.as_ref().unwrap()))?,
        vec![2; 1024]
    );
    assert!(
        db::camera_recording_rules::get_rule(rule.id, &config.db)
            .await?
            .unwrap()
            .last_completed_at
            .is_none(),
        "Manual save must not start an automation cooldown"
    );
    Ok(())
}
