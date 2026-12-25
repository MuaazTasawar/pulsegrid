use domain::device::Location;
use domain::{AppError, Device, DeviceId, Scope, ServerMessage, TokenSigner};
use infra::redis::DeviceLocationRecord;
use infra::{
    DeviceLocationStore, DeviceRepository, EnrolmentKeyRepository, RevocationStore, ShardRegistry,
    WsTicketStore,
};
use uuid::Uuid;

use crate::config::DeviceEnrolment;
use crate::services::enrolment_service::{hash_key, looks_like_key};

/// Everything the device service needs, bundled so `DeviceService::new`
/// stays readable.
#[derive(Clone)]
pub struct DeviceServiceParts {
    pub repo: DeviceRepository,
    pub signer: TokenSigner,
    pub locations: DeviceLocationStore,
    pub revocations: RevocationStore,
    pub tickets: WsTicketStore,
    pub shards: ShardRegistry,
    pub nats: infra::nats::Client,
    pub enrolment_keys: EnrolmentKeyRepository,
    /// Whether registering needs an enrolment key.
    pub enrolment: DeviceEnrolment,
    /// How long a device's location record stays in Redis.
    pub location_ttl_secs: u64,
    /// How long a revocation outlives the longest-lived token.
    pub revocation_ttl_secs: u64,
    pub ws_ticket_ttl_secs: u64,
}

/// Result of a location update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationUpdate {
    pub shard_prefix: String,
    pub shard_changed: bool,
    /// The worker that owns the new shard, when the shard changed.
    pub ws_url: Option<String>,
}

/// A one-time WebSocket ticket and where to use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsTicket {
    pub ticket: String,
    pub shard_prefix: String,
    pub ws_url: Option<String>,
    pub expires_in_secs: u64,
}

#[derive(Clone)]
pub struct DeviceService {
    p: DeviceServiceParts,
}

impl DeviceService {
    pub fn new(parts: DeviceServiceParts) -> Self {
        Self { p: parts }
    }

    /// Writes the device's current location where the fanout workers can
    /// read it (to verify its shard and to filter by alert radius).
    async fn publish_location(&self, device: &Device) -> Result<(), AppError> {
        self.p
            .locations
            .set(
                device.id.0,
                &DeviceLocationRecord {
                    lat: device.location.lat,
                    lon: device.location.lon,
                    shard_prefix: device.shard_prefix.clone(),
                    org: device.org.clone(),
                },
                self.p.location_ttl_secs,
            )
            .await
    }

    /// Best effort: telling a worker to notify the device is a courtesy and
    /// must never fail the request that triggered it.
    async fn notify_device(&self, device_id: Uuid, message: &ServerMessage) {
        if let Err(e) = infra::nats::publish_control(&self.p.nats, device_id, message).await {
            tracing::warn!(%device_id, error = ?e, "could not publish control message");
        }
    }

    /// Registers a device. `enrolment_key` is what the device sent in
    /// `X-Enrolment-Key`. A key that is sent is always checked, even when
    /// registration is open, so the device is counted against it; without
    /// one, registration works only when it is open. A missing or unusable
    /// key is `Unauthorized`, with no hint of which it was.
    pub async fn register(
        &self,
        lat: f64,
        lon: f64,
        enrolment_key: Option<&str>,
    ) -> Result<(Device, String), AppError> {
        let location = Location::new(lat, lon)?;
        let mut device = Device::register(location)?;

        let key_id = match enrolment_key {
            Some(key) => {
                if !looks_like_key(key) {
                    return Err(AppError::Unauthorized);
                }
                let enrolled = self.p.enrolment_keys.enrol(&device, &hash_key(key)).await?;
                let enrolled = enrolled.ok_or(AppError::Unauthorized)?;
                device.org = enrolled.org;
                Some(enrolled.key_id)
            }
            None if self.p.enrolment == DeviceEnrolment::Key => return Err(AppError::Unauthorized),
            None => {
                self.p.repo.insert(&device).await?;
                None
            }
        };

        if let Err(e) = self.publish_location(&device).await {
            // Do not leave a device behind that no worker could ever verify,
            // nor a key's place taken by it.
            if let Err(cleanup) = self.p.repo.delete(device.id).await {
                tracing::error!(error = ?cleanup, "could not roll back device registration");
            } else if let Some(key_id) = key_id {
                if let Err(cleanup) = self.p.enrolment_keys.release(key_id).await {
                    tracing::warn!(%key_id, error = ?cleanup, "could not give back an enrolment key's place");
                }
            }
            return Err(e);
        }

        let token = self.p.signer.issue(device.id.0)?;
        Ok((device, token))
    }

    pub async fn update_location(
        &self,
        device_id: Uuid,
        lat: f64,
        lon: f64,
    ) -> Result<LocationUpdate, AppError> {
        let mut device = self.p.repo.find_active_by_id(DeviceId(device_id)).await?;
        let new_location = Location::new(lat, lon)?;
        let moved = new_location != device.location;
        let shard_changed = moved && device.update_location(new_location)?;
        self.p
            .repo
            .update_location(
                device.id,
                device.location,
                &device.geohash,
                &device.shard_prefix,
            )
            .await?;
        self.publish_location(&device).await?;

        let mut ws_url = None;
        if shard_changed {
            ws_url = self
                .p
                .shards
                .lookup_shard(&device.shard_prefix)
                .await
                .unwrap_or(None);
            self.notify_device(
                device_id,
                &ServerMessage::ShardChanged {
                    shard_prefix: device.shard_prefix.clone(),
                    ws_url: ws_url.clone(),
                },
            )
            .await;
        } else if moved {
            // Same shard, new spot: the worker holding the socket needs the new
            // position so it filters alerts by where the device really is.
            self.notify_device(
                device_id,
                &ServerMessage::LocationUpdated {
                    lat: new_location.lat,
                    lon: new_location.lon,
                },
            )
            .await;
        }

        Ok(LocationUpdate {
            shard_prefix: device.shard_prefix,
            shard_changed,
            ws_url,
        })
    }

    /// Marks the device as alive (and keeps its location record from expiring).
    pub async fn heartbeat(&self, device_id: Uuid) -> Result<(), AppError> {
        let device = self.p.repo.find_active_by_id(DeviceId(device_id)).await?;
        self.p.repo.touch(device.id).await?;
        self.publish_location(&device).await
    }

    /// Issues a new token to a device whose present one is still good, so
    /// that a device in use never has to register again. The old token stays
    /// valid until it expires: if the answer is lost, the device can still
    /// ask again. Like a ticket, it is refused by the database too.
    pub async fn renew_token(&self, device_id: Uuid) -> Result<String, AppError> {
        let device = self.p.repo.find_active_by_id(DeviceId(device_id)).await?;
        self.p.signer.issue(device.id.0)
    }

    /// How long a token issued now is valid.
    pub fn token_lifetime_secs(&self) -> i64 {
        self.p.signer.ttl_hours() * 3600
    }

    /// Issues a single-use ticket for opening the device's WebSocket.
    pub async fn issue_ws_ticket(&self, device_id: Uuid) -> Result<WsTicket, AppError> {
        // A revoked device is refused here even if Redis has forgotten the
        // revocation: without a ticket it cannot open a WebSocket.
        let device = self.p.repo.find_active_by_id(DeviceId(device_id)).await?;
        // Refresh the location record too, so the worker can always verify
        // the device even if Redis was flushed since it last moved.
        self.publish_location(&device).await?;

        let ticket = domain::new_ws_ticket();
        self.p
            .tickets
            .issue(&ticket, device_id, self.p.ws_ticket_ttl_secs)
            .await?;

        let ws_url = self
            .p
            .shards
            .lookup_shard(&device.shard_prefix)
            .await
            .unwrap_or(None);
        Ok(WsTicket {
            ticket,
            shard_prefix: device.shard_prefix,
            ws_url,
            expires_in_secs: self.p.ws_ticket_ttl_secs,
        })
    }

    /// `DeviceNotFound` if the device belongs to an organisation the
    /// operator may not touch, as if it did not exist.
    pub async fn check_scope(&self, device_id: Uuid, scope: &Scope) -> Result<(), AppError> {
        match scope.org_name() {
            // The action itself finds out whether the device exists.
            None => Ok(()),
            Some(_) => self.p.repo.check_scope(DeviceId(device_id), scope).await,
        }
    }

    /// Operator action: the device's token stops working at once and any live
    /// socket is told to close, but the device record is kept.
    pub async fn revoke(&self, device_id: Uuid) -> Result<(), AppError> {
        // The durable record first: it also checks that the device exists,
        // so a typo cannot fill the revocation list. Then the fast list in
        // Redis, which takes effect on the very next request.
        self.p.repo.mark_revoked(DeviceId(device_id)).await?;
        self.p
            .revocations
            .revoke(device_id, self.p.revocation_ttl_secs)
            .await?;
        self.notify_device(device_id, &ServerMessage::Revoked).await;
        Ok(())
    }

    /// For devices already marked revoked in the database (a revoked
    /// enrolment key's devices): their tokens stop working at once and any
    /// live socket is told to close. Returns how many could not be put on
    /// the fast list; those are still refused, by the database check.
    pub async fn finish_revocations(&self, device_ids: &[Uuid]) -> usize {
        let mut failed = 0;
        for &device_id in device_ids {
            if let Err(e) = self
                .p
                .revocations
                .revoke(device_id, self.p.revocation_ttl_secs)
                .await
            {
                tracing::warn!(%device_id, error = ?e, "could not add a device to the revocation list");
                failed += 1;
            }
            self.notify_device(device_id, &ServerMessage::Revoked).await;
        }
        failed
    }

    /// Deregisters the device: its token stops working at once, its data is
    /// deleted, and any live socket is told to close.
    pub async fn delete(&self, device_id: Uuid) -> Result<(), AppError> {
        // Revoke first, so the token is already useless even if a later
        // step fails.
        self.p
            .revocations
            .revoke(device_id, self.p.revocation_ttl_secs)
            .await?;
        let existed = self.p.repo.delete(DeviceId(device_id)).await?;
        if let Err(e) = self.p.locations.delete(device_id).await {
            tracing::warn!(%device_id, error = ?e, "could not delete the device location record");
        }
        self.notify_device(device_id, &ServerMessage::Revoked).await;

        if existed {
            Ok(())
        } else {
            Err(AppError::DeviceNotFound(device_id.to_string()))
        }
    }
}
