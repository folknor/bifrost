//! Decide whether to deliver an answered attempt or admit another one.

use super::{
    Attempt, AttemptBudget, AuthBudget, Bearer, Capacity, Delivery, Error, Exchange, FinalResponse,
    FollowRedirects, TransmissionState, backoff_for, is_conflict_status, read_capped_response_body,
    server_wait_refusal, status_error_is_replayable, status_evidence,
};
use crate::redirect::{RedirectAction, classify_redirect, classify_redirect_with_mode};
use crate::telemetry::{RetryReason, WaitSource};
use crate::wire::Response;
use http::StatusCode;

impl Exchange<'_> {
    /// Only a delivered response transfers its permits to the caller.
    /// Ok(None) means the next pass starts at admission with no claims.
    pub(super) async fn handle_response(
        &mut self,
        response: Response,
        receipt: FinalResponse,
        attempt: Attempt,
    ) -> Result<Option<Delivery>, Error> {
        let status = receipt.status;
        // A forward proxy's 407 is never origin data. Do not drain a
        // potentially stalled body or latch a downstream proxy's refusal.
        if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED
            && attempt.route.as_ref().is_some_and(|route| route.forward)
        {
            return Err(Error::ProxyAuthenticationResponse {
                final_response: receipt,
            });
        }

        if !status.is_success() && !self.statuses_as_data.contains(&status) {
            if status.as_u16() >= 400 {
                // Publish holds before a slow diagnostic drain.
                if let Some(observer) = &self.error_status_observer {
                    observer(&receipt);
                }
                let evidence = self.drain(response, receipt, true).await?;
                if status == StatusCode::UNAUTHORIZED
                    && let Some(bearer) = attempt.bearer
                {
                    self.refresh(evidence, bearer, attempt.capacity).await?;
                } else {
                    self.retry_status(evidence, attempt.replayable, attempt.capacity)
                        .await?;
                }
                return Ok(None);
            }
            if !status.is_redirection() {
                return Err(status_evidence(self.drain(response, receipt, false).await?));
            }
            match self.redirect_action(&receipt) {
                Err(error) => {
                    self.history.attempts.push(status_evidence(receipt));
                    return Err(error);
                }
                Ok(RedirectAction::Follow(step)) => {
                    let evidence = self.drain(response, receipt, false).await?;
                    self.history.attempts.push(status_evidence(evidence));
                    self.redirects.follow()?;
                    // Only a followed hop gets its debit back.
                    attempt.capacity.refund();
                    self.hop
                        .follow(step, self.hop_policy.as_deref(), self.account)?;
                    crate::telemetry::retrying(
                        RetryReason::Redirect,
                        self.attempts.used,
                        None,
                        Some(status),
                    );
                    self.attempts = AttemptBudget::new(self.policy.max_attempts);
                    self.auth_budget = AuthBudget(false);
                    self.hop_claims = None;
                    return Ok(None);
                }
                Ok(RedirectAction::PassThrough) => {}
            }
        }
        Ok(Some(Delivery {
            response,
            receipt,
            permit: attempt.capacity.permit,
        }))
    }

    /// On a failed drain the acknowledged response is still evidence,
    /// including any diagnostic prefix the observer saw.
    async fn drain(
        &mut self,
        response: Response,
        mut receipt: FinalResponse,
        observe: bool,
    ) -> Result<FinalResponse, Error> {
        let observer = if observe {
            self.error_observer.as_ref()
        } else {
            None
        };
        if let Err(error) = read_capped_response_body(
            response,
            &mut receipt,
            self.account,
            self.clock.deadline(),
            &self.bytes_in,
            observer,
        )
        .await
        {
            self.history.attempts.push(status_evidence(receipt));
            return Err(error);
        }
        Ok(receipt)
    }

    fn redirect_action(&self, receipt: &FinalResponse) -> Result<RedirectAction, Error> {
        let FollowRedirects::Enabled(policy) = &self.redirect_policy else {
            return Ok(RedirectAction::PassThrough);
        };
        let hop = &self.hop;
        let action = if let Some(hop_policy) = &self.hop_policy {
            classify_redirect_with_mode(
                policy,
                &hop.method,
                &hop.url,
                receipt.status,
                &receipt.headers,
                hop_policy.method_rewrite(),
            )?
        } else {
            classify_redirect(
                policy,
                &hop.method,
                &hop.url,
                receipt.status,
                &receipt.headers,
            )?
        };
        if let RedirectAction::Follow(step) = &action
            && self
                .redirect_guard
                .as_ref()
                .is_some_and(|guard| !guard(&hop.url, &step.next_url))
        {
            return Err(Error::RedirectRejected {
                message: format!(
                    "request redirect guard rejected {} -> {}",
                    hop.url, step.next_url
                ),
            });
        }
        Ok(action)
    }

    async fn refresh(
        &mut self,
        evidence: FinalResponse,
        Bearer {
            source,
            token: rejected_token,
            ..
        }: Bearer,
        capacity: Capacity,
    ) -> Result<(), Error> {
        let deadline = self.clock.deadline();
        // If the diagnostic drain used the remaining time, users
        // still need the rejected credential's sign-in guidance.
        if deadline.check_body().is_err() || !self.auth_budget.take() {
            return Err(Error::AuthLost {
                transmission_state: Some(TransmissionState::Acknowledged),
                final_response: Some(evidence),
                claims: self.hop_claims.take().map(|(claims, _)| claims),
            });
        }
        self.hop_claims = crate::claims::claims_challenge(&evidence.headers)
            .map(|claims| (claims, evidence.clone()));
        self.history.attempts.push(status_evidence(evidence));
        capacity.refund();
        let replacement = self
            .refresh_replacement(source.as_ref(), rejected_token)
            .await?;
        crate::telemetry::retrying(
            RetryReason::AuthRefresh,
            self.attempts.used,
            None,
            Some(StatusCode::UNAUTHORIZED),
        );
        self.refreshed_token = Some((source, replacement));
        self.attempts.discard_current();

        Ok(())
    }

    // A replacement can expire in admission before the retry goes out.
    // Renew it with the same claims or the user can get a sign-in prompt
    // even though silent acquisition succeeded.
    pub(super) async fn refresh_replacement(
        &mut self,
        source: &dyn crate::TokenSource,
        used: crate::AccessToken,
    ) -> Result<crate::AccessToken, Error> {
        let refresh = match &self.hop_claims {
            Some((challenge, _)) => source.refresh_with_claims(used, challenge),
            None => source.refresh_if_unchanged(used),
        };
        match self.clock.deadline().bound(refresh).await? {
            // The issuer refused for good after a claims
            // challenge: the user must sign in, and that sign-in
            // must still request the claims. A transient issuer
            // failure stays the refresh failure it is.
            // A coordinating source bypasses the refresher and
            // can hand the issuer's 401 or 403 back directly.
            Err(error)
                if self.hop_claims.is_some() && crate::auth::is_terminal_auth_error(&error) =>
            {
                let (claims, first) = self.hop_claims.take().expect("checked");
                Err(Error::AuthLost {
                    transmission_state: Some(TransmissionState::Acknowledged),
                    final_response: Some(first),
                    claims: Some(claims),
                })
            }
            result => result,
        }
    }

    async fn retry_status(
        &mut self,
        evidence: FinalResponse,
        replayable: bool,
        capacity: Capacity,
    ) -> Result<(), Error> {
        let deadline = self.clock.deadline();
        let status = evidence.status;
        let attempt = self.attempts.used;
        let policy = &self.policy;
        if status == StatusCode::UNAUTHORIZED
            && self.hop_policy.is_none()
            && self.hop.auth_self_stripped
            && !self.hop.auth_for_next_hop
        {
            return Err(Error::UnauthenticatedRedirectHop {
                message: format!(
                    "redirect hop to {} answered 401 after the redirect walker stripped \
                         Authorization on a cross-origin hop; the account credential was never \
                         presented to this hop",
                    self.hop.url
                ),
                final_response: evidence,
            });
        }
        // An expired request must still report the conflict so the
        // user can refresh stale state before retrying the write.
        if is_conflict_status(status) && deadline.check_body().is_err() {
            return Err(status_evidence(evidence));
        }
        let throttled_at_deadline =
            status == StatusCode::TOO_MANY_REQUESTS && deadline.check_body().is_err();
        if !throttled_at_deadline && !policy.statuses.contains(&status) && !status.is_server_error()
        {
            return Err(status_evidence(evidence));
        }
        // The body drain counts toward the receipt-anchored hint.
        let retry_after = evidence.retry_after;
        self.retry_after_history.extend(retry_after);
        let allowed = status_error_is_replayable(status, replayable);
        if throttled_at_deadline || !self.attempts.can_retry() || !allowed {
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err(Error::RateLimited {
                    final_response: evidence,
                });
            }
            return Err(Error::RetryBudgetExhausted {
                final_response: Some(evidence),
                retry_after_history: std::mem::take(&mut self.retry_after_history),
                stop_reason: if allowed {
                    crate::RetryStopReason::AttemptBudget
                } else {
                    crate::RetryStopReason::ReplayForbidden
                },
            });
        }
        // The effective wait is the server's, never shorter than
        // local backoff: a `Retry-After: 0` or an already elapsed
        // hint must not retry hot.
        let backoff = backoff_for(policy, attempt);
        let server_wait = retry_after.map(|hint| hint.min_delay(std::time::SystemTime::now()));
        let wait = server_wait.map_or(backoff, |server| server.max(backoff));
        let wait_source = if server_wait.is_some_and(|server| server > backoff) {
            WaitSource::Server
        } else {
            WaitSource::Backoff
        };
        // Return the uncapped hint when the caller must pace the retry.
        if wait > policy.max_absorbed_wait || !deadline.fits(wait) {
            crate::telemetry::wait_returned(status, wait);
            return Err(server_wait_refusal(
                status,
                evidence,
                std::mem::take(&mut self.retry_after_history),
            ));
        }
        // A throttled attempt must keep its debit so sibling
        // requests cannot spend the quota it just used.
        if status == StatusCode::TOO_MANY_REQUESTS {
            drop(capacity);
        } else {
            capacity.refund();
        }
        crate::telemetry::retrying(
            RetryReason::Status,
            attempt,
            Some((wait, wait_source)),
            Some(status),
        );

        let started = tokio::time::Instant::now();
        let slept = deadline.sleep(wait).await;
        // A timer can wake past a deadline the wait fitted when
        // it was checked. The received failure and its hint are
        // still the caller's best pacing evidence, so they win
        // over a bare timeout.
        if slept.is_err() || deadline.remaining().is_err() {
            return Err(server_wait_refusal(
                status,
                evidence,
                std::mem::take(&mut self.retry_after_history),
            ));
        }
        crate::telemetry::waited(wait_source, started.elapsed());
        self.history.attempts.push(status_evidence(evidence));
        Ok(())
    }
}
