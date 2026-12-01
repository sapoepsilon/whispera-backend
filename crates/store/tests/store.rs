use whispera_store::{Device, NewMessage, Store, StoreError};

/// SQLite in a temp dir, plus a fresh Postgres database when
/// `WHISPERA_TEST_POSTGRES_URL` (an admin URL) is set and the `postgres` feature is on.
async fn stores() -> (tempfile::TempDir, Vec<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("t.db").display());
    let mut v = vec![Store::connect(&url).await.unwrap()];
    if let Some(pg) = pg_store().await {
        v.push(pg);
    }
    (dir, v)
}

#[cfg(feature = "postgres")]
async fn pg_store() -> Option<Store> {
    use sqlx::Connection;
    let admin = std::env::var("WHISPERA_TEST_POSTGRES_URL").ok()?;
    let name = format!("wtest_{}", &whispera_proto::sign::new_device_id()[4..]);
    let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut c)
        .await
        .unwrap();
    let (base, _) = admin.rsplit_once('/').unwrap();
    Some(Store::connect(&format!("{base}/{name}")).await.unwrap())
}

#[cfg(not(feature = "postgres"))]
async fn pg_store() -> Option<Store> {
    None
}

fn device(id: &str, account: &str) -> Device {
    Device {
        id: id.into(),
        account_id: account.into(),
        name: "n".into(),
        platform: "ios".into(),
        link_pub: "BA==".into(),
        approve_pub: None,
        kem_pub: Some("kem".into()),
        apns_token: Some("abcd".into()),
        apns_env: Some("sandbox".into()),
        created_at: 10,
        revoked_at: None,
        role: None,
    }
}

#[tokio::test]
async fn rejects_memory_and_unknown_urls() {
    assert!(matches!(
        Store::connect("sqlite::memory:").await,
        Err(StoreError::UnsupportedUrl)
    ));
    assert!(matches!(
        Store::connect("mysql://x").await,
        Err(StoreError::UnsupportedUrl)
    ));
}

#[tokio::test]
async fn accounts_upsert_is_stable() {
    let (_d, all) = stores().await;
    for s in all {
        accounts_upsert_is_stable_on(s).await;
    }
}

async fn accounts_upsert_is_stable_on(s: Store) {
    let a = s.upsert_account("iss", "sub", 1).await.unwrap();
    let b = s.upsert_account("iss", "sub", 2).await.unwrap();
    assert_eq!(a, b);
    assert!(a.id.starts_with("acc_"));
    let c = s.upsert_account("iss", "other", 3).await.unwrap();
    assert_ne!(a.id, c.id);
    assert_eq!(s.get_account(&a.id).await.unwrap(), Some(a));
    assert_eq!(s.get_account("acc_missing").await.unwrap(), None);
}

#[tokio::test]
async fn device_role_round_trips() {
    let (_d, all) = stores().await;
    for s in all {
        device_role_round_trips_on(s).await;
    }
}

async fn device_role_round_trips_on(s: Store) {
    let acc = s.upsert_account("iss", "sub", 1).await.unwrap();
    let host = Device {
        role: Some(whispera_store::ROLE_HOST.into()),
        ..device("dev_host", &acc.id)
    };
    s.insert_device(&host).await.unwrap();
    s.insert_device(&device("dev_plain", &acc.id))
        .await
        .unwrap();
    let got = s.get_device("dev_host").await.unwrap().unwrap();
    assert_eq!(got, host);
    assert!(got.is_host());
    assert!(!s.get_device("dev_plain").await.unwrap().unwrap().is_host());
}

#[tokio::test]
async fn devices_and_revoke() {
    let (_d, all) = stores().await;
    for s in all {
        devices_and_revoke_on(s).await;
    }
}

async fn devices_and_revoke_on(s: Store) {
    let acc = s.upsert_account("iss", "sub", 1).await.unwrap();
    let other = s.upsert_account("iss", "x", 1).await.unwrap();
    s.insert_device(&device("dev_a", &acc.id)).await.unwrap();
    s.insert_device(&device("dev_b", &acc.id)).await.unwrap();
    assert_eq!(s.list_devices(&acc.id).await.unwrap().len(), 2);
    assert_eq!(s.count_active_devices(&acc.id).await.unwrap(), 2);
    let got = s.get_device("dev_a").await.unwrap().unwrap();
    assert_eq!(got, device("dev_a", &acc.id));
    // wrong account can't revoke
    assert!(!s.revoke_device(&other.id, "dev_a", 5).await.unwrap());
    s.mailbox_insert(&NewMessage {
        recipient_device: "dev_a",
        sender_device: "dev_b",
        ciphertext: b"x",
        created_at: 1,
        expires_at: 100,
    })
    .await
    .unwrap();
    assert!(s.revoke_device(&acc.id, "dev_a", 5).await.unwrap());
    assert!(!s.revoke_device(&acc.id, "dev_a", 6).await.unwrap());
    let a = s.get_device("dev_a").await.unwrap().unwrap();
    assert_eq!(a.revoked_at, Some(5));
    assert_eq!(a.apns_token, None);
    assert_eq!(s.count_active_devices(&acc.id).await.unwrap(), 1);
    assert!(s.mailbox_fetch("dev_a", 0, 0, 10).await.unwrap().is_empty());
    s.clear_apns_token("dev_b", "nope").await.unwrap();
    assert!(s
        .get_device("dev_b")
        .await
        .unwrap()
        .unwrap()
        .apns_token
        .is_some());
    s.clear_apns_token("dev_b", "abcd").await.unwrap();
    assert!(s
        .get_device("dev_b")
        .await
        .unwrap()
        .unwrap()
        .apns_token
        .is_none());
    // set_apns: set, clear, refused for revoked/unknown devices.
    assert!(s
        .set_apns("dev_b", Some(("ef01", "production")))
        .await
        .unwrap());
    let b = s.get_device("dev_b").await.unwrap().unwrap();
    assert_eq!(b.apns_token.as_deref(), Some("ef01"));
    assert_eq!(b.apns_env.as_deref(), Some("production"));
    assert!(s.set_apns("dev_b", None).await.unwrap());
    let b = s.get_device("dev_b").await.unwrap().unwrap();
    assert_eq!((b.apns_token, b.apns_env), (None, None));
    assert!(!s
        .set_apns("dev_a", Some(("ef01", "sandbox")))
        .await
        .unwrap());
    assert!(!s.set_apns("dev_zz", None).await.unwrap());
    assert_eq!(
        s.get_device("dev_a").await.unwrap().unwrap().apns_token,
        None
    );
}

#[tokio::test]
async fn mailbox_seq_ack_and_expiry() {
    let (_d, all) = stores().await;
    for s in all {
        mailbox_seq_ack_and_expiry_on(s).await;
    }
}

async fn mailbox_seq_ack_and_expiry_on(s: Store) {
    let acc = s.upsert_account("iss", "sub", 1).await.unwrap();
    s.insert_device(&device("dev_a", &acc.id)).await.unwrap();
    s.insert_device(&device("dev_b", &acc.id)).await.unwrap();
    let mut seqs = vec![];
    for (i, exp) in [100, 100, 20].into_iter().enumerate() {
        let (id, seq) = s
            .mailbox_insert(&NewMessage {
                recipient_device: "dev_b",
                sender_device: "dev_a",
                ciphertext: &[i as u8; 3],
                created_at: 10,
                expires_at: exp,
            })
            .await
            .unwrap();
        assert!(id.starts_with("msg_"));
        seqs.push(seq);
    }
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
    let u = s.mailbox_usage("dev_b", 50).await.unwrap();
    assert_eq!((u.messages, u.bytes), (2, 6));
    let m = s.mailbox_fetch("dev_b", 0, 50, 10).await.unwrap();
    assert_eq!(m.len(), 2);
    assert_eq!(m[1].ciphertext, vec![1u8; 3]);
    assert_eq!(s.mailbox_ack("dev_b", seqs[0]).await.unwrap(), 1);
    assert_eq!(s.mailbox_fetch("dev_b", 0, 50, 10).await.unwrap().len(), 1);
    assert_eq!(s.mailbox_purge_expired(50).await.unwrap(), 1);
    assert_eq!(s.mailbox_ack("dev_b", i64::MAX).await.unwrap(), 1);
    // seq never reused after everything was deleted
    let (_, next) = s
        .mailbox_insert(&NewMessage {
            recipient_device: "dev_b",
            sender_device: "dev_a",
            ciphertext: b"z",
            created_at: 10,
            expires_at: 100,
        })
        .await
        .unwrap();
    assert!(next > seqs[2]);
}

#[tokio::test]
async fn mac_unreachable_bookkeeping() {
    let (_d, all) = stores().await;
    for s in all {
        mac_unreachable_bookkeeping_on(s).await;
    }
}

async fn mac_unreachable_bookkeeping_on(s: Store) {
    let acc = s.upsert_account("iss", "sub", 1).await.unwrap();
    let other = s.upsert_account("iss", "x", 1).await.unwrap();
    let mac = Device {
        platform: "macos".into(),
        apns_token: None,
        apns_env: None,
        ..device("dev_mac", &acc.id)
    };
    s.insert_device(&mac).await.unwrap();
    s.insert_device(&device("dev_phone", &acc.id))
        .await
        .unwrap();
    s.insert_device(&device("dev_quiet", &acc.id))
        .await
        .unwrap();
    s.insert_device(&device("dev_far", &other.id))
        .await
        .unwrap();

    // Defaults: off, never seen; an unseen Mac is not watched.
    assert_eq!(
        s.mac_unreachable_minutes("dev_phone").await.unwrap(),
        Some(0)
    );
    assert_eq!(s.mac_unreachable_minutes("dev_nope").await.unwrap(), None);
    assert_eq!(s.last_seen("dev_mac").await.unwrap(), None);
    s.touch_last_seen("dev_mac", 100).await.unwrap();
    s.touch_last_seen("dev_mac", 50).await.unwrap();
    assert_eq!(s.last_seen("dev_mac").await.unwrap(), Some(100));
    assert!(
        s.watched_macs().await.unwrap().is_empty(),
        "nobody opted in"
    );

    // Opt in (another account's opt-in does not count).
    assert!(s.set_mac_unreachable_minutes("dev_far", 5).await.unwrap());
    assert!(s.watched_macs().await.unwrap().is_empty());
    assert!(s
        .set_mac_unreachable_minutes("dev_phone", 10)
        .await
        .unwrap());
    assert!(!s.set_mac_unreachable_minutes("dev_nope", 10).await.unwrap());
    let w = s.watched_macs().await.unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].id, "dev_mac");
    assert_eq!(w[0].last_seen_at, 100);
    let subs = s.alert_subscribers(&acc.id, "dev_mac").await.unwrap();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].id, "dev_phone");
    assert_eq!(subs[0].mac_unreachable_minutes, 10);
    assert_eq!(subs[0].apns_token, "abcd");

    // One outstanding alert per pair.
    assert!(s
        .insert_unreachable_alert("dev_mac", "dev_phone", 700)
        .await
        .unwrap());
    assert!(!s
        .insert_unreachable_alert("dev_mac", "dev_phone", 800)
        .await
        .unwrap());
    assert_eq!(
        s.unreachable_alerts("dev_mac").await.unwrap(),
        vec![("dev_phone".to_string(), 700)]
    );
    // Opting out clears that phone's outstanding alerts.
    assert!(s.set_mac_unreachable_minutes("dev_phone", 0).await.unwrap());
    assert!(s.unreachable_alerts("dev_mac").await.unwrap().is_empty());
    assert!(s.watched_macs().await.unwrap().is_empty());

    assert!(s
        .set_mac_unreachable_minutes("dev_phone", 10)
        .await
        .unwrap());
    assert!(s
        .insert_unreachable_alert("dev_mac", "dev_phone", 700)
        .await
        .unwrap());
    s.delete_unreachable_alert("dev_mac", "dev_phone")
        .await
        .unwrap();
    assert!(s.unreachable_alerts("dev_mac").await.unwrap().is_empty());

    // Revoking either side drops outstanding alerts.
    assert!(s
        .insert_unreachable_alert("dev_mac", "dev_phone", 700)
        .await
        .unwrap());
    assert!(s.revoke_device(&acc.id, "dev_phone", 900).await.unwrap());
    assert!(s.unreachable_alerts("dev_mac").await.unwrap().is_empty());
    assert!(s
        .alert_subscribers(&acc.id, "dev_mac")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn stt_usage_accumulates_per_account_and_day() {
    let (_dir, stores) = stores().await;
    for s in stores {
        assert_eq!(s.stt_seconds_used("acc_a", 20_000).await.unwrap(), 0);
        assert_eq!(s.add_stt_seconds("acc_a", 20_000, 7).await.unwrap(), 7);
        assert_eq!(s.add_stt_seconds("acc_a", 20_000, 5).await.unwrap(), 12);
        assert_eq!(s.add_stt_seconds("acc_b", 20_000, 3).await.unwrap(), 3);
        assert_eq!(s.add_stt_seconds("acc_a", 20_001, 1).await.unwrap(), 1);
        assert_eq!(s.stt_seconds_used("acc_a", 20_000).await.unwrap(), 12);
    }
}

fn rec(id: &str, account: &str, client: Option<&str>, ms: i64) -> whispera_store::Recording {
    whispera_store::Recording {
        id: id.into(),
        account_id: account.into(),
        client_id: client.map(String::from),
        created_at_ms: ms,
        stored_at: ms / 1000,
        duration_s: Some(1.5),
        bytes: 100,
        content_type: "audio/wav".into(),
        engine: "apple".into(),
        model: None,
        language: None,
        text: Some("t".into()),
    }
}

#[tokio::test]
async fn recordings_crud_paging_and_idempotency() {
    let (_dir, stores) = stores().await;
    for s in stores {
        assert!(s
            .insert_recording(&rec("rec_a", "acc_1", Some("c1"), 1000))
            .await
            .unwrap());
        assert!(!s
            .insert_recording(&rec("rec_b", "acc_1", Some("c1"), 2000))
            .await
            .unwrap());
        assert!(s
            .insert_recording(&rec("rec_c", "acc_1", None, 3000))
            .await
            .unwrap());
        assert!(s
            .insert_recording(&rec("rec_d", "acc_1", None, 3000))
            .await
            .unwrap());
        assert!(s
            .insert_recording(&rec("rec_e", "acc_2", Some("c1"), 1000))
            .await
            .unwrap());
        assert_eq!(s.recordings_bytes("acc_1").await.unwrap(), 300);
        assert_eq!(s.recordings_bytes("acc_x").await.unwrap(), 0);
        let got = s
            .recording_by_client_id("acc_1", "c1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, rec("rec_a", "acc_1", Some("c1"), 1000));
        assert!(s.get_recording("acc_2", "rec_a").await.unwrap().is_none());

        let ids =
            |v: Vec<whispera_store::Recording>| v.into_iter().map(|r| r.id).collect::<Vec<_>>();
        let p1 = s.list_recordings("acc_1", None, 2).await.unwrap();
        assert_eq!(ids(p1.clone()), vec!["rec_d", "rec_c"]);
        let last = p1.last().unwrap();
        let p2 = s
            .list_recordings("acc_1", Some((last.created_at_ms, &last.id)), 2)
            .await
            .unwrap();
        assert_eq!(ids(p2), vec!["rec_a"]);

        assert!(s
            .update_recording_transcript("acc_1", "rec_c", Some("new"), Some("m"), None, None)
            .await
            .unwrap());
        let c = s.get_recording("acc_1", "rec_c").await.unwrap().unwrap();
        assert_eq!(c.text.as_deref(), Some("new"));
        assert_eq!(c.duration_s, Some(1.5));
        assert!(!s
            .update_recording_transcript("acc_2", "rec_c", None, None, None, None)
            .await
            .unwrap());

        assert_eq!(
            s.expired_recordings(2, 10).await.unwrap(),
            vec![
                ("acc_1".to_string(), "rec_a".to_string()),
                ("acc_2".to_string(), "rec_e".to_string())
            ]
        );
        assert!(s.delete_recording("acc_1", "rec_a").await.unwrap());
        assert!(!s.delete_recording("acc_1", "rec_a").await.unwrap());
    }
}
