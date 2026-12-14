use std::{
    ffi::OsStr,
    fs::File,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, RwLock},
    thread,
    time::Duration,
};

use super::{Replay, Result};

const RELOAD_INTERVAL: Duration = Duration::from_secs(60);

pub(crate) struct ReplaySource {
    current: Arc<RwLock<ReplayState>>,
}

struct ReplayState {
    snapshot: Arc<Replay>,
    available_for_discovery: bool,
}

impl ReplaySource {
    pub(in crate::markets) fn start(
        root: &Path,
        name: &OsStr,
        now: i64,
        reload: bool,
    ) -> Result<Self> {
        let file = Replay::open_capture(root, name)?;
        let current = Arc::new(RwLock::new(ReplayState {
            snapshot: Arc::new(Replay::read_capture(&file, now)?),
            available_for_discovery: true,
        }));
        if reload {
            let mut accepted = file;
            let root = root.to_path_buf();
            let name = name.to_os_string();
            let source = Arc::downgrade(&current);
            thread::Builder::new()
                .name("market-replay".into())
                .spawn(move || {
                    loop {
                        thread::sleep(RELOAD_INTERVAL);
                        let Some(current) = source.upgrade() else {
                            return;
                        };
                        if let Err(error) = crate::http::now_ms()
                            .and_then(|now| refresh(&current, &mut accepted, &root, &name, now))
                        {
                            eprintln!("market replay reload rejected: {error}");
                        }
                    }
                })?;
        }
        Ok(Self { current })
    }

    pub(in crate::markets) fn snapshot(&self) -> Result<Arc<Replay>> {
        self.current
            .read()
            .map(|state| Arc::clone(&state.snapshot))
            .map_err(|_| "market replay lock poisoned".into())
    }
}

impl glitch_feeds::instrument_catalog::CatalogAdapter for ReplaySource {
    fn instruments(&self) -> Result<Vec<glitch_feeds::instrument_catalog::Instrument>> {
        use glitch_feeds::instrument_catalog::{Instrument, InstrumentId, Product};

        let state = self
            .current
            .read()
            .map_err(|_| "market replay lock poisoned")?;
        if !state.available_for_discovery {
            return Err("market replay discovery failed".into());
        }
        Ok(state
            .snapshot
            .pools()
            .map(|pool| {
                Instrument::data_listing(
                    InstrumentId {
                        venue: pool.venue.into(),
                        network: "mainnet".into(),
                        native_id: pool.contract.into(),
                        product: Product::Spot {},
                    },
                    "WETH".into(),
                    "USDC".into(),
                    crate::markets::instruments::PUBLIC_MARKET_OPERATIONS.to_vec(),
                )
            })
            .collect())
    }
}

fn refresh(
    current: &RwLock<ReplayState>,
    accepted: &mut File,
    root: &Path,
    name: &OsStr,
    now: i64,
) -> Result<()> {
    let replacement = read_replacement(accepted, root, name, now);
    let mut state = current.write().map_err(|_| "market replay lock poisoned")?;
    state.available_for_discovery = replacement.is_ok();
    if let Some((candidate, replay)) = replacement? {
        state.snapshot = Arc::new(replay);
        *accepted = candidate;
    }
    Ok(())
}

fn read_replacement(
    accepted: &File,
    root: &Path,
    name: &OsStr,
    now: i64,
) -> Result<Option<(File, Replay)>> {
    let candidate = Replay::open_capture(root, name)?;
    let installed = candidate
        .metadata()
        .map_err(|_| "cannot inspect candidate replay")?;
    let previous = accepted
        .metadata()
        .map_err(|_| "cannot inspect accepted replay")?;
    if (installed.dev(), installed.ino()) == (previous.dev(), previous.ino()) {
        return Ok(None);
    }
    let replay = Replay::read_capture(&candidate, now)?;
    Ok(Some((candidate, replay)))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use glitch_feeds::instrument_catalog::{AdmissionError, Catalog, Operation};
    use serde_json::json;

    use super::*;
    use crate::markets::replay::{CONTRACT, tests::snapshot};

    #[test]
    fn refresh_validates_replacements_before_switching_routes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("market-replay.json");
        let staged = root.path().join("next.json");
        let name = path.file_name().ok_or("missing filename")?;
        let now = 1_800_000_000_000;
        let capture = |block, time| json!({"chain_id": 1, "contract": CONTRACT, "snapshots": [snapshot(block, time, 2_000_000_000)]});
        let install = |bytes: &[u8]| -> Result<()> {
            fs::write(&staged, bytes)?;
            fs::rename(&staged, &path)?;
            Ok(())
        };

        install(&serde_json::to_vec(&capture(101, now - 12_000))?)?;
        let mut accepted = Replay::open_capture(root.path(), name)?;
        let first = Arc::new(Replay::read_capture(&accepted, now)?);
        let source = ReplaySource {
            current: Arc::new(RwLock::new(ReplayState {
                snapshot: Arc::clone(&first),
                available_for_discovery: true,
            })),
        };
        let route = "/api/markets/ETH-USDC/venues/captured-pool/book";

        refresh(&source.current, &mut accepted, root.path(), name, now)?;
        assert!(Arc::ptr_eq(&source.snapshot()?, &first));
        let initial = Catalog::discover(&[&source])?;
        let listing = initial
            .instruments()
            .next()
            .ok_or("missing replay listing")?;
        assert_eq!(
            initial.revalidate(initial.revision(), &listing.id, &[Operation::Quotes]),
            Ok(())
        );

        install(b"invalid")?;
        assert!(refresh(&source.current, &mut accepted, root.path(), name, now).is_err());
        assert!(Arc::ptr_eq(&source.snapshot()?, &first));
        let degraded = Catalog::discover(&[&source])?;
        assert_eq!(degraded.unavailable_adapters(), 1);
        assert_eq!(degraded.instruments().count(), 0);
        assert_eq!(
            degraded.revalidate(initial.revision(), &listing.id, &[Operation::Quotes]),
            Err(AdmissionError::RevisionChanged)
        );

        fs::remove_file(&path)?;
        assert!(refresh(&source.current, &mut accepted, root.path(), name, now).is_err());
        symlink("next.json", &path)?;
        fs::write(&staged, serde_json::to_vec(&capture(102, now))?)?;
        assert!(refresh(&source.current, &mut accepted, root.path(), name, now).is_err());
        assert!(Arc::ptr_eq(&source.snapshot()?, &first));

        fs::rename(&staged, &path)?;
        refresh(&source.current, &mut accepted, root.path(), name, now)?;
        let recovered = Catalog::discover(&[&source])?;
        assert_eq!(recovered.unavailable_adapters(), 0);
        assert_eq!(
            recovered.revalidate(recovered.revision(), &listing.id, &[Operation::Quotes]),
            Ok(())
        );
        assert_eq!(
            source
                .snapshot()?
                .route(route, "", now)?
                .1
                .get("source_time_ms"),
            Some(&json!(now))
        );
        assert_eq!(
            first.route(route, "", now)?.1.get("source_time_ms"),
            Some(&json!(now - 12_000))
        );
        Ok(())
    }
}
