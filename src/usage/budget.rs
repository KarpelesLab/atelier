//! A session shares one spending limit across its chat providers, model
//! roles and threads. Concurrent requests may already be in flight when a
//! response brings us to the limit. Never hold this lock during a request.

use std::sync::{Mutex, MutexGuard};

use super::{PriceConfig, Record, cost_of, price_of};

#[derive(Debug, Default)]
pub(crate) struct Budget(Mutex<Option<Account>>);

#[derive(Debug, Default)]
struct Account {
    prices: Vec<PriceConfig>,
    spent: f64,
    roundoff: f64,
    limit: f64,
    warned: bool,
    announced_stop: bool,
    invalid_cli_price: Option<String>,
}

/// Identifies a local refusal, so the agent can save the finished steps
/// and avoid suggesting that the endpoint could not be reached.
#[derive(Debug)]
pub(crate) struct BudgetError(String);

impl std::fmt::Display for BudgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BudgetError {}

impl Budget {
    fn account(&self) -> MutexGuard<'_, Option<Account>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reapplying settings (e.g. after /trust) must preserve prior spending.
    pub(crate) fn configure(&self, limit: Option<f64>, prices: &[PriceConfig]) -> Option<String> {
        let mut guard = self.account();
        let Some(limit) = limit else {
            *guard = None;
            return None;
        };
        let account = guard.get_or_insert_default();
        account.prices = prices.to_vec();
        account.invalid_cli_price = None;
        if !limit.is_finite() || limit < 0.0 {
            account.limit = 0.0;
            return Some(
                "budget.session must be finite and non-negative. Priced requests are blocked."
                    .into(),
            );
        }
        account.limit = limit;
        None
    }

    /// Check before sending a request. A model without prices or with
    /// explicitly zero prices stays usable after the limit is reached.
    pub(crate) fn check(&self, provider: &str, model: &str) -> Result<(), BudgetError> {
        let guard = self.account();
        let Some(account) = guard.as_ref() else {
            return Ok(());
        };
        if let Some(model) = &account.invalid_cli_price {
            return Err(BudgetError(format!(
                "invalid [[price]] for {model}. The session budget requires finite, non-negative prices"
            )));
        }
        let Some(price) = price_of(&account.prices, provider, model) else {
            return Ok(());
        };
        let rates = [
            price.input,
            price.output,
            price.cached.unwrap_or(price.input),
        ];
        if rates.iter().any(|r| !r.is_finite() || *r < 0.0) {
            return Err(BudgetError(format!(
                "invalid [[price]] for {provider}/{model}. The session budget requires finite, non-negative prices"
            )));
        }
        if account.spent >= account.limit && rates.iter().any(|&r| r > 0.0) {
            return Err(BudgetError(format!(
                "session budget exhausted ({} spent, limit {}). No request sent to {provider}/{model}",
                account.spent, account.limit
            )));
        }
        Ok(())
    }

    /// A CLI can pick a different model or start a subagent mid-turn. Once
    /// the budget is exhausted, stop the whole next turn, including workers
    /// whose model is unknown until they finish.
    pub(crate) fn check_cli(&self, provider: &str, model: &str) -> Result<(), BudgetError> {
        self.check(provider, model)?;
        if let Some((spent, limit)) = self.progress()
            && spent >= limit
        {
            return Err(BudgetError(format!(
                "session budget exhausted ({spent} spent, limit {limit}). No request sent to {provider}"
            )));
        }
        Ok(())
    }

    pub(super) fn charge(&self, record: &Record) {
        let mut guard = self.account();
        if let Some(account) = guard.as_mut()
            && let Some(price) = price_of(&account.prices, &record.provider, &record.model)
        {
            // A CLI can report a model we could not validate before launch.
            // An invalid price must never lower the account or turn it NaN.
            if [price.input, price.output, price.cached.unwrap_or_default()]
                .iter()
                .any(|r| !r.is_finite() || *r < 0.0)
            {
                account.invalid_cli_price = Some(format!("{}/{}", record.provider, record.model));
                return;
            }
            // Compensated summation keeps ten charges of 0.1 from leaving
            // the account just below 1.0 and admitting an eleventh.
            let due = cost_of(record, price) - account.roundoff;
            let spent = account.spent + due;
            account.roundoff = (spent - account.spent) - due;
            account.spent = spent;
        }
    }

    pub(crate) fn progress(&self) -> Option<(f64, f64)> {
        self.account().as_ref().map(|a| (a.spent, a.limit))
    }

    /// The UI thread delivers notices, including for costs incurred by
    /// background tasks. Emit each threshold just once.
    pub(crate) fn take_notice(&self) -> Option<String> {
        let mut guard = self.account();
        let account = guard.as_mut()?;
        if account.announced_stop || account.spent == 0.0 {
            return None;
        }
        let message = if account.spent >= account.limit {
            account.announced_stop = true;
            "limit reached. Further priced requests will be blocked"
        } else if !account.warned && account.spent >= 0.8 * account.limit {
            account.warned = true;
            "at least 80% used"
        } else {
            return None;
        };
        Some(format!(
            "Session budget ({} spent of {}) — {message}",
            account.spent, account.limit
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::provider::endpoint::Provider;
    use crate::settings::Settings;

    fn request(completion_tokens: u64) -> Record {
        Record {
            ts: 0,
            provider: "env".into(),
            model: "test".into(),
            project: String::new(),
            prompt_tokens: 0,
            completion_tokens,
            cached_tokens: 0,
            duration_ms: 0,
            reported_cost_usd: None,
        }
    }

    #[test]
    fn user_budget_is_shared_across_providers_and_survives_reapplying_settings() {
        let project: Settings = tomlproc::serde::from_str(
            r#"
            [budget]
            session = 20.0
            [[provider]]
            name = "other"
            base_url = "http://unused.test/v1"
            [[price]]
            model = "test"
            input = 0.0
            output = 1.0
            [[price]]
            model = "env/test"
            input = 0.0
            output = 1000.0
            [[price]]
            model = "free"
            input = 0.0
            output = 0.0
        "#,
        )
        .unwrap();
        let user: Settings = tomlproc::serde::from_str("[budget]\nsession = 1.0").unwrap();
        let mut cfg = Config::single(
            Provider::from_env("http://unused.test/v1".into(), None),
            "test".into(),
        );
        cfg.apply_settings(&project, &Settings::default());
        assert_eq!(cfg.budget.progress(), None);
        cfg.apply_settings(&project, &user);
        assert_eq!(Settings::layered(&user, &project).budget.session, Some(1.0));
        let child = cfg.clone();
        child.resolve("test").provider.budget.charge(&request(800));
        assert_eq!(cfg.budget.progress(), Some((0.8, 1.0)));
        assert!(cfg.budget.take_notice().unwrap().contains("80%"));
        assert!(cfg.budget.take_notice().is_none());
        cfg.apply_settings(&project, &user);
        assert!(cfg.budget.check("env", "test").is_ok());
        cfg.budget.charge(&request(250));
        assert!(
            child
                .budget
                .take_notice()
                .unwrap()
                .contains("limit reached")
        );
        assert!(cfg.budget.take_notice().is_none());
        assert!(
            cfg.resolve("other/test")
                .provider
                .budget
                .check("other", "test")
                .is_err()
        );
        assert!(cfg.budget.check("env", "free").is_ok());
        assert!(cfg.budget.check("env", "unpriced").is_ok());
    }

    #[test]
    fn fractional_charges_stop_at_the_limit() {
        let budget = Budget::default();
        let price = PriceConfig {
            model: "test".into(),
            input: 0.0,
            output: 100.0,
            cached: None,
        };
        budget.configure(Some(1.0), &[price]);
        for _ in 0..10 {
            budget.check("env", "test").unwrap();
            budget.charge(&request(1000));
        }
        assert_eq!(budget.progress(), Some((1.0, 1.0)));
        assert!(budget.check("env", "test").is_err());
        assert!(budget.check_cli("claude", "unknown").is_err());
        assert!(budget.check_cli("codex", "unknown").is_err());
    }

    #[test]
    fn invalid_limits_and_prices_cannot_turn_off_a_budget() {
        let budget = Budget::default();
        let mut price = PriceConfig {
            model: "test".into(),
            input: 1.0,
            cached: None,
            output: 0.0,
        };
        for limit in [f64::NAN, f64::INFINITY, -1.0] {
            assert!(
                budget
                    .configure(Some(limit), std::slice::from_ref(&price))
                    .is_some()
            );
            assert!(budget.check("env", "test").is_err());
        }
        price.output = -1.0;
        budget.configure(Some(1.0), &[price]);
        assert!(budget.check("env", "test").is_err());
    }
}
