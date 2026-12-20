use std::{error::Error, fs, path::PathBuf, time::SystemTime};

use glitch_lab::{evidence::InspectionLedger, gate, study::StudyDeclaration};
use glitch_store::ArtifactStore;

pub const USAGE: &str = "glitch-lab gate <declaration.toml> <registry.sqlite3> <artifact-dir> <development.json> <holdout.json> [<reference-development.json> <reference-holdout.json>]
       glitch-lab gate freeze <declaration.toml> <registry.sqlite3> <artifact-dir>";

pub fn run(args: &[PathBuf]) -> Result<String, Box<dyn Error>> {
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis(),
    )?;
    match args {
        [operation, declaration, registry, artifact_dir] if operation.as_os_str() == "freeze" => {
            let study = StudyDeclaration::from_toml(&fs::read_to_string(declaration)?)?;
            let digest = gate::freeze(&study, &ArtifactStore::new(artifact_dir))?;
            InspectionLedger::open(registry, "")?.seal(&gate::holdout_window(&study)?, now)?;
            Ok(digest)
        }
        [
            declaration,
            registry,
            artifact_dir,
            development,
            holdout,
            references @ ..,
        ] if matches!(references.len(), 0 | 2) => {
            let reference_paths = match references {
                [reference_development, reference_holdout] => {
                    Some((reference_development.as_path(), reference_holdout.as_path()))
                }
                _ => None,
            };
            let study = StudyDeclaration::from_toml(&fs::read_to_string(declaration)?)?;
            let verdict = gate::run(
                &study,
                &ArtifactStore::new(artifact_dir),
                registry,
                development,
                holdout,
                reference_paths,
                now,
            )?;
            Ok(verdict.to_string())
        }
        _ => Err(USAGE.into()),
    }
}
