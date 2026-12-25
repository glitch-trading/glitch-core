mod decode;

use glitch_num::Dec;
pub use glitch_risk::account::AccountError as ReadError;
use glitch_risk::account::{
    AccountSnapshot, Binding, ClockEvidence, ClockSample, DailyBaseline, Network, Venue,
};
use glitch_risk::leverage::LeverageReading;
use serde_json::{Value, json};

use self::decode::{NativeState, active_leverage, decimal, orders, state, symbol};

pub trait PublicInfo {
    fn post(&mut self, network: Network, payload: &Value) -> Result<Value, ReadError>;
}

pub struct AccountReader<'a, T, C> {
    transport: &'a mut T,
    clock: C,
}

impl<'a, T: PublicInfo, C: FnMut() -> ClockSample> AccountReader<'a, T, C> {
    pub fn new(transport: &'a mut T, clock: C) -> Self {
        Self { transport, clock }
    }

    pub fn native_equity(&mut self, binding: Binding) -> Result<(Dec, ClockEvidence), ReadError> {
        let observation = self.observe(&binding, Venue::Default)?;
        Ok((observation.state.equity, observation.clock))
    }

    pub fn snapshot(
        &mut self,
        binding: Binding,
        venue: Venue,
        baseline: impl FnOnce(i64) -> Result<DailyBaseline, ReadError>,
    ) -> Result<AccountSnapshot, ReadError> {
        let mut snapshot = self.snapshot_without_baseline(binding, venue)?;
        snapshot.apply_daily_baseline(&baseline(snapshot.clock.exchange_ms)?)?;
        Ok(snapshot)
    }

    pub fn snapshot_without_baseline(
        &mut self,
        binding: Binding,
        venue: Venue,
    ) -> Result<AccountSnapshot, ReadError> {
        let observed = self.observe(&binding, venue)?;
        Ok(AccountSnapshot {
            binding,
            venue,
            equity: observed.state.equity,
            positions: observed.state.positions,
            marks: observed.state.marks,
            margins: observed.state.margins,
            cross: observed.state.cross,
            orders: observed.orders,
            daily_pnl: None,
            started: observed.started,
            clock: observed.clock,
            withdrawable: observed.state.withdrawable,
            opening_equity: None,
        })
    }

    // keep: Clearinghouse reads bracket the per-coin read; the earlier exchange time bounds its freshness.
    pub fn user_leverage(
        &mut self,
        binding: &Binding,
        venue: Venue,
        coin: &str,
    ) -> Result<LeverageReading, ReadError> {
        symbol(&Value::from(coin), venue)?;
        let started = (self.clock)();
        let user = binding.address();
        let state_request = json!({"type":"clearinghouseState","user":user,"dex":venue.dex()});
        let leverage_request = json!({"type":"activeAssetData","user":user,"coin":coin});
        let mut query = |request: &Value| {
            self.transport
                .post(binding.network(), request)
                .map_err(|_| error("Public leverage request failed; no reading available"))
        };
        let first = state(&query(&state_request)?, venue)?;
        let setting = active_leverage(&query(&leverage_request)?, user, coin)?;
        let latest = state(&query(&state_request)?, venue)?;
        let received = (self.clock)();
        if !started.check_elapsed(received, 5) {
            return Err(error(
                "Leverage request exceeded 5 seconds or local clock jumped",
            ));
        }
        if first.at > latest.at || !started.within_exchange_skew(first.at) {
            return Err(error("Initial exchange timestamp stale or reversed"));
        }
        let position_disagrees = [&first, &latest].iter().any(|observed| {
            observed
                .margins
                .get(coin)
                .is_some_and(|margin| margin.setting != setting)
        });
        if position_disagrees {
            return Err(error("Position leverage disagrees with user leverage"));
        }
        let clock = ClockEvidence {
            exchange_ms: first.at,
            received,
        };
        clock.check(received, 5)?;
        Ok(LeverageReading {
            instrument: coin.to_owned(),
            setting,
            clock,
        })
    }

    fn observe(&mut self, binding: &Binding, venue: Venue) -> Result<Observation, ReadError> {
        let started = (self.clock)();
        let dex = venue.dex();
        let user = binding.address();
        let mode_request = json!({"type":"userAbstraction","user":user});
        let state_request = json!({"type":"clearinghouseState","user":user,"dex":dex});
        let orders_request = json!({"type":"frontendOpenOrders","user":user,"dex":dex});
        let mut query = |request: &Value| {
            self.transport
                .post(binding.network(), request)
                .map_err(|_| error("Public account request failed; no snapshot available"))
        };
        let mode = query(&mode_request)?;
        if !matches!(mode.as_str(), Some("disabled" | "default")) {
            return Err(error(
                "Only segregated accounts are supported; abstraction must be disabled/default",
            ));
        }
        let first = state(&query(&state_request)?, venue)?;
        let raw_orders = query(&orders_request)?;
        let mids = query(&json!({"type":"allMids","dex":dex}))?;
        let repeated = query(&orders_request)?;
        let mut latest = state(&query(&state_request)?, venue)?;
        if query(&mode_request)? != mode {
            return Err(error(
                "Account abstraction changed during snapshot acquisition",
            ));
        }
        let received = (self.clock)();
        if !started.check_elapsed(received, 5) {
            return Err(error(
                "Account request exceeded 5 seconds or local clock jumped",
            ));
        }
        if first.at > latest.at || !started.within_exchange_skew(first.at) {
            return Err(error("Initial exchange timestamp stale or reversed"));
        }
        let clock = ClockEvidence {
            exchange_ms: latest.at,
            received,
        };
        clock.check(received, 5)?;
        let open = orders(&raw_orders, latest.at, venue)?;
        let positions_agree = first.positions.len() == latest.positions.len()
            && first.positions.iter().all(|(symbol, size)| {
                latest
                    .positions
                    .get(symbol)
                    .is_some_and(|latest| latest.compare(size).is_eq())
            })
            && first.margins.iter().all(|(symbol, margin)| {
                latest
                    .margins
                    .get(symbol)
                    .is_some_and(|latest| latest.setting == margin.setting)
            });
        if !positions_agree || open != orders(&repeated, latest.at, venue)? {
            return Err(error(
                "Account exposure changed during snapshot; retry read-only acquisition",
            ));
        }
        let mids = mids
            .as_object()
            .ok_or_else(|| error("Malformed midpoint response"))?;
        for symbol in latest
            .positions
            .keys()
            .chain(open.iter().map(|order| &order.symbol))
        {
            let mid = mids
                .get(symbol)
                .ok_or_else(|| ReadError(format!("Missing public valuation for {symbol}")))?;
            let mid = decimal(mid, "midpoint", true)?;
            latest
                .marks
                .entry(symbol.clone())
                .and_modify(|mark| {
                    if mid.compare(mark).is_gt() {
                        *mark = mid;
                    }
                })
                .or_insert(mid);
        }
        if first.withdrawable.compare(&latest.withdrawable).is_lt() {
            latest.withdrawable = first.withdrawable;
        }
        Ok(Observation {
            state: latest,
            orders: open,
            clock,
            started,
        })
    }
}

struct Observation {
    state: NativeState,
    orders: Vec<glitch_risk::account::OpenOrder>,
    clock: ClockEvidence,
    started: ClockSample,
}

fn error(message: &str) -> ReadError {
    ReadError(message.into())
}
