mod utils;

use crate::utils::KubeTestUtil;
use k8s_openapi::api::coordination::v1::Lease;
use kube::api::{Patch, PatchParams};
use kube_leader_election::{LeaseLock, LeaseLockParams, LeaseLockResult};
use serde_json::json;
use std::time::Duration;

const ROUNDS: usize = 100;

/// Mark the lease as held by `holder` and expired a minute ago
async fn expire_lease(api: &kube::Api<Lease>, name: &str, holder: &str) -> anyhow::Result<()> {
    let past = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60);
    let past = format!("{:.6}", past.display_with_offset(jiff::tz::Offset::UTC));
    let patch = json!({
        "spec": {
            "holderIdentity": holder,
            "acquireTime": past,
            "renewTime": past,
            "leaseDurationSeconds": 15,
        }
    });
    api.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await?;
    Ok(())
}

/// Race two candidates for an expired lease. Returns the number of rounds in which both of
/// them were told they hold it and the number of rounds in which neither got it.
/// `previous_holder` is who held the lease before it expired.
async fn race(
    namespace: &str,
    lease_name: &str,
    previous_holder: &str,
) -> anyhow::Result<(usize, usize)> {
    const HOLDER_ID_01: &str = "concurrent-acquire-holder01";
    const HOLDER_ID_02: &str = "concurrent-acquire-holder02";

    KubeTestUtil::create_namespace(namespace)?;
    KubeTestUtil::delete_lease(namespace, lease_name)?;

    let client = kube::Client::try_default().await?;
    let api: kube::Api<Lease> = kube::Api::namespaced(client.clone(), namespace);
    let lock = |holder_id: &str| {
        LeaseLock::new(
            client.clone(),
            namespace,
            LeaseLockParams {
                holder_id: holder_id.into(),
                lease_name: lease_name.into(),
                lease_ttl: Duration::from_secs(15),
            },
        )
    };
    let leadership_01 = lock(HOLDER_ID_01);
    let leadership_02 = lock(HOLDER_ID_02);

    // create the lease
    leadership_01.try_acquire_or_renew().await?;

    let previous_holder = match previous_holder {
        "holder01" => HOLDER_ID_01,
        other => other,
    };

    let mut both_acquired = 0;
    let mut none_acquired = 0;
    for _ in 0..ROUNDS {
        expire_lease(&api, lease_name, previous_holder).await?;

        let (res_01, res_02) = tokio::join!(
            leadership_01.try_acquire_or_renew(),
            leadership_02.try_acquire_or_renew()
        );
        let acquired = [res_01?, res_02?]
            .iter()
            .filter(|res| matches!(res, LeaseLockResult::Acquired(_)))
            .count();
        match acquired {
            2 => both_acquired += 1,
            0 => none_acquired += 1,
            _ => {}
        }
    }

    KubeTestUtil::delete_namespace(namespace)?;

    Ok((both_acquired, none_acquired))
}

/// Two candidates find the same expired lease of a third holder; only one may win it.
#[tokio::test]
async fn only_one_candidate_acquires_an_expired_lease() -> anyhow::Result<()> {
    let (both, none) = race(
        "concurrent-acquire",
        "concurrent-acquire-test",
        "gone-holder",
    )
    .await?;
    println!("both candidates acquired the lease in {both} of {ROUNDS} rounds, none in {none}");
    assert_eq!((both, none), (0, 0));
    Ok(())
}

/// The expired holder renews while the other candidate takes the lease over; only one
/// of them may be told it holds the lease.
#[tokio::test]
async fn renew_does_not_win_over_a_new_holder() -> anyhow::Result<()> {
    let (both, none) = race("concurrent-renew", "concurrent-renew-test", "holder01").await?;
    println!("both the old and the new holder hold the lease in {both} of {ROUNDS} rounds, none in {none}");
    assert_eq!((both, none), (0, 0));
    Ok(())
}
