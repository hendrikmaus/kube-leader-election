use k8s_openapi::api::coordination::v1::Lease;
use kube::api::{PatchParams, PostParams};
use kube::ResourceExt;
use serde_json::json;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("could not get the Lease from Kubernetes: {0}")]
    GetLease(kube::Error),

    #[error("could not create the Lease in Kubernetes: {0}")]
    CreateLease(kube::Error),

    #[error("failed to acquire the Lease in Kubernetes: {0}")]
    AcquireLease(kube::Error),

    #[error("failed to renew the Lease in Kubernetes: {0}")]
    RenewLease(kube::Error),

    #[error("failed to traverse the Lease spec from Kubernetes at key `{key:}`")]
    TraverseLease { key: String },

    #[error("got unexpected Kubernetes API error: {response:}")]
    ApiError { response: Box<kube::error::Status> },

    #[error("aborted to release lock because we are not leading, the lock is held by {leader:}")]
    ReleaseLockWhenNotLeading { leader: String },

    #[error("failed to release the lock in Kubernetes: {0}")]
    ReleaseLease(kube::Error),

    #[error("error deserializing response")]
    SerdeError(#[from] serde_json::Error),

    #[error(transparent)]
    Kube(#[from] kube::Error),

    #[error(transparent)]
    JiffError(#[from] jiff::Error),
}

/// Formats a Timestamp with microsecond precision and +00:00 offset
fn format_timestamp(ts: jiff::Timestamp) -> String {
    format!("{:.6}", ts.display_with_offset(jiff::tz::Offset::UTC))
}

/// Represent a `LeaseLock` mechanism to try and acquire leadership status
pub struct LeaseLock {
    /// Parameters to describe the Lease
    params: LeaseLockParams,

    /// Handle to interact with Kubernetes Leases
    lease_api: kube::Api<Lease>,
}

/// Parameters to create a `LeaseLock` lock
#[derive(Debug)]
pub struct LeaseLockParams {
    /// Name of the Kubernetes Lease resource
    pub lease_name: String,

    /// Identity of the entity which wants to acquire the lock on the Lease
    pub holder_id: String,

    /// Lifetime of the lease
    pub lease_ttl: std::time::Duration,
}

/// Result of a `try_acquire_or_renew` call on a `LeaseLock`
#[derive(Debug)]
pub enum LeaseLockResult {
    /// Indicates that the leadership was acquired or renewed
    Acquired(Lease),
    
    /// Indicates that the leadership was not acquired
    NotAcquired(Lease),
}

impl LeaseLockResult {
    pub fn lease(&self) -> Option<&Lease> {
        match self {
            Self::Acquired(lease) => Some(lease),
            Self::NotAcquired(lease) => Some(lease),
        }
    }
}

impl LeaseLock {
    /// Create a new `LeaseLock`
    #[must_use]
    pub fn new(client: kube::Client, namespace: &str, params: LeaseLockParams) -> Self {
        LeaseLock {
            params,
            lease_api: kube::Api::namespaced(client, namespace),
        }
    }

    /// Try to acquire the lock on the Kubernetes 'Lease' resource.
    ///
    /// Returns `LeaseLockResult` with information on the current state.
    pub async fn try_acquire_or_renew(&self) -> Result<LeaseLockResult, Error> {
        return match self.lease_api.get(&self.params.lease_name).await {
            Ok(l) => {
                if self.are_we_leading(&l)? {
                    let lease = match self.renew_lease(&l).await {
                        Err(Error::RenewLease(e)) if is_conflict(&e) => {
                            return self.lost_race().await
                        }
                        res => res?,
                    };
                    log::debug!("successfully renewed lease {}", l.name_any());

                    Ok(LeaseLockResult::Acquired(lease))
                } else if self.has_lease_expired(&l)? {
                    let lease = match self.acquire_lease(&l).await {
                        Err(Error::AcquireLease(e)) if is_conflict(&e) => {
                            return self.lost_race().await
                        }
                        res => res?,
                    };
                    log::info!("successfully acquired lease {}", lease.name_any());

                    Ok(LeaseLockResult::Acquired(lease))
                } else {
                    log::info!(
                        "lease is held by {} and has not yet expired",
                        l.spec
                            .as_ref()
                            .ok_or(Error::TraverseLease {
                                key: "spec".to_string()
                            })?
                            .holder_identity
                            .as_ref()
                            .ok_or(Error::TraverseLease {
                                key: "spec.holderIdentity".to_string()
                            })?
                    );

                    Ok(LeaseLockResult::NotAcquired(l))
                }
            }
            Err(kube::Error::Api(api_err)) => {
                if api_err.code != 404 {
                    return Err(Error::ApiError { response: api_err });
                }

                let lease = match self.create_lease().await {
                    Err(Error::CreateLease(e)) if is_conflict(&e) => return self.lost_race().await,
                    res => res?,
                };
                log::info!("successfully acquired lease {}", lease.name_any());

                Ok(LeaseLockResult::Acquired(lease))
            }
            Err(e) => Err(e.into()),
        };
    }

    /// Another candidate changed the Lease between our read and our write, so we did not get it.
    /// Report the Lease as it is now.
    async fn lost_race(&self) -> Result<LeaseLockResult, Error> {
        let lease = self
            .lease_api
            .get(&self.params.lease_name)
            .await
            .map_err(Error::GetLease)?;
        log::info!(
            "lease {} was changed by another candidate",
            lease.name_any()
        );

        Ok(LeaseLockResult::NotAcquired(lease))
    }

    /// Helper to determine if the current lease identity has leadership
    fn are_we_leading(&self, lease: &Lease) -> Result<bool, Error> {
        let holder_id = lease
            .spec
            .as_ref()
            .ok_or(Error::TraverseLease {
                key: "spec".to_string(),
            })?
            .holder_identity
            .as_ref()
            .ok_or(Error::TraverseLease {
                key: "spec.holderIdentity".to_string(),
            })?;

        Ok(holder_id.eq(&self.params.holder_id))
    }

    /// Helper to determine if the given lease has expired and can be acquired
    fn has_lease_expired(&self, lease: &Lease) -> Result<bool, Error> {
        let now = jiff::Timestamp::now();
        let spec = lease.spec.as_ref().ok_or(Error::TraverseLease {
            key: "spec".to_string(),
        })?;
        let last_renewed = spec
            .renew_time
            .as_ref()
            .ok_or(Error::TraverseLease {
                key: "spec.renewTime".to_string(),
            })?
            .0;
        let lease_duration = spec
            .lease_duration_seconds
            .as_ref()
            .ok_or(Error::TraverseLease {
                key: "spec.leaseDurationSeconds".to_string(),
            })?;
        let timeout =
            last_renewed.checked_add(jiff::SignedDuration::from_secs(*lease_duration as i64))?;

        Ok(now.gt(&timeout))
    }

    /// Create a `Lease` resource in Kubernetes
    async fn create_lease(&self) -> Result<Lease, Error> {
        let now = format_timestamp(jiff::Timestamp::now());

        let lease: Lease = serde_json::from_value(json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": &self.params.lease_name },
            "spec": {
                "acquireTime": now.as_str(),
                "renewTime": now.as_str(),
                "holderIdentity": &self.params.holder_id,
                "leaseDurationSeconds": self.params.lease_ttl.as_secs(),
                "leaseTransitions": 0
            }
        }))?;

        self.lease_api
            .create(&PostParams::default(), &lease)
            .await
            .map_err(Error::CreateLease)
    }

    /// Acquire the `Lease` resource
    async fn acquire_lease(&self, lease: &Lease) -> Result<Lease, Error> {
        let now = format_timestamp(jiff::Timestamp::now());
        let transitions = &lease
            .spec
            .as_ref()
            .ok_or(Error::TraverseLease {
                key: "spec".to_string(),
            })?
            .lease_transitions
            .ok_or(Error::TraverseLease {
                key: "spec.leaseTransitions".to_string(),
            })?;

        // The resourceVersion makes the patch conditional: it fails with 409 Conflict if
        // another candidate wrote the Lease after we read it.
        let patch = json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": {
                "name": &self.params.lease_name,
                "resourceVersion": lease.resource_version(),
            },
            "spec": {
                "acquireTime": now.as_str(),
                "renewTime": now.as_str(),
                "leaseTransitions": transitions + 1,
                "holderIdentity": &self.params.holder_id,
                "leaseDurationSeconds": self.params.lease_ttl.as_secs(),
            }
        });
        let patch = kube::api::Patch::Merge(&patch);

        self.lease_api
            .patch(
                &self.params.lease_name,
                &PatchParams::apply(&self.params.holder_id),
                &patch,
            )
            .await
            .map_err(Error::AcquireLease)
    }

    /// Renew the `Lease` resource, unless it changed since we read it
    async fn renew_lease(&self, lease: &Lease) -> Result<Lease, Error> {
        let patch = json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": {
                "name": &self.params.lease_name,
                "resourceVersion": lease.resource_version(),
            },
            "spec": {
                "renewTime": format_timestamp(jiff::Timestamp::now()),
                "leaseDurationSeconds": self.params.lease_ttl.as_secs(),
            }
        });
        let patch = kube::api::Patch::Merge(&patch);

        self.lease_api
            .patch(
                &self.params.lease_name,
                &PatchParams::apply(&self.params.holder_id),
                &patch,
            )
            .await
            .map_err(Error::RenewLease)
    }

    /// Release the lock if we hold it
    pub async fn step_down(&self) -> Result<(), Error> {
        let lease = self
            .lease_api
            .get(&self.params.lease_name)
            .await
            .map_err(Error::GetLease)?;

        if !self.are_we_leading(&lease)? {
            let leader = lease
                .spec
                .ok_or(Error::TraverseLease {
                    key: "spec".to_string(),
                })?
                .holder_identity
                .ok_or(Error::TraverseLease {
                    key: "spec.holderIdentity".to_string(),
                })?;
            return Err(Error::ReleaseLockWhenNotLeading { leader });
        }

        let now = format_timestamp(jiff::Timestamp::now());
        // Do not release a Lease that another candidate has taken since we read it.
        let patch = json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": {
                "name": &self.params.lease_name,
                "resourceVersion": lease.resource_version(),
            },
            "spec": {
                "acquireTime": now.as_str(),
                "renewTime": now.as_str(),
                "leaseDurationSeconds": 1,
                "holderIdentity": ""
            }
        });
        let patch = kube::api::Patch::Merge(&patch);

        self.lease_api
            .patch(
                &self.params.lease_name,
                &PatchParams::apply(&self.params.holder_id),
                &patch,
            )
            .await
            .map_err(Error::ReleaseLease)?;

        log::info!("successfully released lease {}", lease.name_any());

        Ok(())
    }
}

/// The API server rejected a write because the object changed since it was read
fn is_conflict(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(status) if status.code == 409)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_timestamp() {
        assert_eq!("1970-01-01T00:00:00.000000+00:00", format_timestamp(jiff::Timestamp::UNIX_EPOCH));
    }
}
