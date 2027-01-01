//! Resolve credentials and reserve capacity for one wire attempt.

use super::{
    AccessToken, Attempt, Bearer, Capacity, ConcurrencyLimit, ConcurrencyPermit, Error, Exchange,
    RateDebit, request_is_replayable,
};
use crate::hold::{GateHit, HoldWatch};
use crate::precedence::Precedence;
use http::header::AUTHORIZATION;
use std::sync::Arc;
use tokio::time::Instant;

enum Stop<'a> {
    Held(GateHit<'a>),
    Expired,
    Failed(Error),
}

impl From<Error> for Stop<'_> {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl<'a> Exchange<'a> {
    /// Each pass owns its queue positions, permits and armed debit. Returning
    /// from it drops them before any hold sleep or credential lookup here.
    pub(super) async fn admit(&mut self) -> Result<Attempt, Error> {
        let mut expiry_bounced = false;
        loop {
            match self.admission_pass(expiry_bounced).await {
                Ok(attempt) => {
                    self.refreshed_token = None;
                    return Ok(attempt);
                }
                Err(Stop::Failed(error)) => return Err(error),
                Err(Stop::Expired) => expiry_bounced = true,
                Err(Stop::Held(hit)) => self.absorb_or_refuse(hit).await?,
            }
        }
    }

    /// Both keys and all attempts spend the same hold allowance. A late
    /// timer wake must preserve the hold as the caller's pacing evidence.
    async fn absorb_or_refuse(&mut self, hit: GateHit<'_>) -> Result<(), Error> {
        let wait = hit.held.deadline.remaining();
        let deadline = self.clock.deadline();
        if hit.absorbing
            && wait <= self.hold_remaining
            && deadline.fits(wait)
            && deadline.sleep(wait).await.is_ok()
            && deadline.remaining().is_ok()
        {
            self.hold_remaining -= wait;
            return Ok(());
        }
        Err(Error::LocalHold {
            key: hit.key.as_str().to_owned(),
            held: hit.held,
            evidence: std::mem::take(&mut self.history).into_evidence(),
        })
    }

    fn check_hold(&self) -> Result<(), Stop<'a>> {
        match self.hold_watch.as_ref().and_then(HoldWatch::current) {
            Some(hit) => Err(Stop::Held(hit)),
            None => Ok(()),
        }
    }

    async fn admission_pass(&mut self, expiry_bounced: bool) -> Result<Attempt, Stop<'a>> {
        self.account.net().check_usable()?;
        let deadline = self.clock.deadline();
        deadline.remaining()?;
        // A known-held mailbox must never queue for mailbox capacity or
        // spend a token lookup.
        self.check_hold()?;
        let source = self.credential_source()?;
        // A method-rewriting redirect can change replay safety.
        let replayable =
            request_is_replayable(self.hop.replay, &self.hop.method, &self.hop.headers);
        let routing = &self.account.net().inner.proxy;
        let route = deadline
            .bound(routing.route(&self.hop.url, &self.hop.headers))
            .await??;
        let key = route.as_ref().and_then(|route| route.key.as_ref());
        if key.is_some_and(|key| routing.is_rejected(key)) {
            self.history
                .ledger
                .record_error(&Error::ProxyAuthentication, replayable);
            return Err(Error::ProxyAuthentication.into());
        }

        // Issuer calls run outside concurrency admission.
        let bearer = match source {
            Some(source) => {
                let (source, token) = self.bearer(source).await?;
                // Framed before the queues: a token no header can carry must
                // not wait its way into a retryable timeout.
                let authorization = match crate::bearer_authorization(&token) {
                    // It gets the one further lookup any expired token gets,
                    // which can return a usable one.
                    Err(_) if !expiry_bounced && token_expired(&token) => {
                        return Err(Stop::Expired);
                    }
                    framed => framed?,
                };
                Some(Bearer {
                    source,
                    token,
                    authorization,
                })
            }
            None if self.hop_policy.is_none() && self.hop.auth_for_next_hop => {
                return Err(Error::InvalidRequest {
                    field: "bearer_auth",
                    detail: "bearer authentication requires an AccountSpec token source".into(),
                }
                .into());
            }
            None => None,
        };
        let capacity = self.reserve().await?;
        // Resolve an expired token outside admission once per dispatch.
        // A persistently stale source is left to the server's answer.
        if !expiry_bounced
            && bearer
                .as_ref()
                .is_some_and(|bearer| token_expired(&bearer.token))
        {
            return Err(Stop::Expired);
        }
        if let Some(policy) = &self.hop_policy {
            // Dialect exclusions can change during either queue wait.
            policy.check_target(&self.hop.method, &self.hop.url, &self.hop.headers)?;
        }
        self.check_hold()?;
        if self.dispatch_guard.as_ref().is_some_and(|admit| !admit()) {
            return Err(Error::Cancelled.into());
        }
        // Check again at dispatch and capture the epoch so a CONNECT
        // refusal cannot relatch a credential cleared in the meantime.
        let proxy = match key {
            Some(key) => {
                let Some(admission) = routing.admit(key) else {
                    self.history
                        .ledger
                        .record_error(&Error::ProxyAuthentication, replayable);
                    return Err(Error::ProxyAuthentication.into());
                };
                Some(admission)
            }
            None => None,
        };
        Ok(Attempt {
            capacity,
            bearer,
            replayable,
            route,
            proxy,
        })
    }

    fn credential_source(&mut self) -> Result<Option<Arc<dyn crate::TokenSource>>, Error> {
        let hop = &mut self.hop;
        // HopPolicy admits its own credentials. Account bearers and caller
        // Authorization headers must pass account admission before lookup.
        match hop.credential(self.hop_policy.as_deref())? {
            Some(crate::HopCredential::Bearer(source)) => {
                return Ok(Some(Arc::clone(source.as_source())));
            }
            Some(crate::HopCredential::Header(value)) => {
                hop.headers.insert(AUTHORIZATION, value);
                return Ok(None);
            }
            Some(_) => return Ok(None),
            None => {}
        }
        let source = self
            .account
            .token_source()
            .filter(|_| hop.auth_for_next_hop);
        if (hop.headers.contains_key(AUTHORIZATION) || source.is_some())
            && let Some(origins) = self.account.trusted_origins()
        {
            if let Some(error) = self.credential_origin_error.take() {
                return Err(error);
            }
            let _admitted = origins.admit_url(&hop.url)?;
        }
        Ok(source.cloned())
    }

    async fn bearer(
        &mut self,
        source: Arc<dyn crate::TokenSource>,
    ) -> Result<(Arc<dyn crate::TokenSource>, AccessToken), Error> {
        let deadline = self.clock.deadline();
        // Keep a 401 replacement across hold and expiry bounces. A coordinating
        // source can still report the rejected token through current(), so
        // refresh an expired replacement against itself, on its own source.
        let token = match &self.refreshed_token {
            Some((prior, token)) if Arc::ptr_eq(&source, prior) => {
                if token_expired(token) {
                    let renewed = self
                        .refresh_replacement(source.as_ref(), token.clone())
                        .await?;
                    self.refreshed_token = Some((Arc::clone(&source), renewed.clone()));
                    renewed
                } else {
                    token.clone()
                }
            }
            _ => deadline.bound(source.current()).await??,
        };
        Ok((source, token))
    }

    async fn reserve(&mut self) -> Result<Capacity, Stop<'a>> {
        // A credential lookup may complete at an expired execution deadline.
        // Check it before entering the potentially unbounded claim wait.
        self.clock.deadline().remaining()?;
        let queued_from = Instant::now();
        let claimed = self
            .clock
            .total()
            .bound(HoldWatch::unless_held(
                self.hold_watch.as_mut(),
                acquire_claims(&self.claims, self.precedence),
            ))
            .await;
        // Even an interrupted claim wait is excluded from execution time.
        self.clock.pause_for(queued_from.elapsed());
        let permit = self.wait_result(claimed)?;
        // A publication at grant wins even if the deadline also expired.
        self.check_hold()?;
        let deadline = self.clock.deadline();
        deadline.remaining()?;
        let debit = if let Some(host) = &self.hop.host {
            let governor = self.account.net().governor();
            let scope = &self.hop.quota_scope;
            let cost = self.hop.cost_units;
            let admitted = deadline
                .bound(HoldWatch::unless_held(
                    self.hold_watch.as_mut(),
                    governor.acquire_as(host, scope, cost, self.precedence),
                ))
                .await;
            let generation = self.wait_result(admitted)??;
            Some(RateDebit::new(
                governor.clone(),
                host.clone(),
                scope.clone(),
                cost,
                generation,
            ))
        } else {
            None
        };
        Ok(Capacity { permit, debit })
    }

    // Both queues prefer a live hold over a simultaneous timeout.
    fn wait_result<T>(&self, result: Result<Result<T, GateHit<'a>>, Error>) -> Result<T, Stop<'a>> {
        match result {
            Ok(grant) => grant.map_err(Stop::Held),
            Err(timeout) => {
                self.check_hold()?;
                Err(timeout.into())
            }
        }
    }
}

async fn acquire_claims(
    claims: &[(ConcurrencyLimit, usize)],
    precedence: Precedence,
) -> Vec<ConcurrencyPermit> {
    let mut permits = Vec::with_capacity(claims.len());
    for (limit, demand) in claims {
        permits.push(limit.acquire_as(*demand, precedence).await);
    }
    permits
}

fn token_expired(token: &AccessToken) -> bool {
    token
        .expires_at()
        .is_some_and(|at| Instant::from_std(at) <= Instant::now())
}
