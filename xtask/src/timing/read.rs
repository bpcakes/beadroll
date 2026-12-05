use super::history::{ROTATE_BYTES, Shape, history};
use super::world::{RUNS, World, bead, profile, write_store};
use crate::workspace::{Failure, json_string};

const READS: [(&str, &[&str]); 6] = [
    ("list", &["list", "--json"]),
    ("show", &["show", "ex-1", "--json"]),
    ("ready", &["ready", "--json"]),
    ("log", &["log", "--limit", "1", "--json"]),
    ("info", &["info", "--json"]),
    ("machines", &["machines", "--json"]),
];

pub(crate) fn measure(count: usize, shape: Shape, label: Option<&str>) -> Result<String, Failure> {
    let bead = bead()?;
    let dir = super::scratch(&format!("read-{}-{count}", shape.name()))?;
    let files = history(count, shape);
    let world = World::new(&dir, bead, ROTATE_BYTES)?;
    let layout = write_store(&world.store(), &files, ROTATE_BYTES)?;
    drop(files);
    world.bead(&["sync"])?;
    world.forget("projection")?;
    let first = world.timed(&["list", "--json"])?;
    let bytes = world.stored_bytes("projection")?;
    let texts = world.stored_bytes("projection-texts")?;
    let mut fields = Vec::new();
    for (name, args) in READS {
        let (mut warm, mut cold) = (f64::INFINITY, f64::INFINITY);
        for _ in 0..RUNS {
            warm = warm.min(world.timed(args)?);
        }
        for _ in 0..RUNS {
            world.forget("projection")?;
            cold = cold.min(world.timed(args)?);
        }
        fields.push(format!(
            "\"{name}_seconds\": {warm:.4}, \"cold_{name}_seconds\": {cold:.4}, "
        ));
    }
    let (mut warm, mut cold) = (f64::INFINITY, f64::INFINITY);
    for run in 0..RUNS {
        let text = format!("write {run}");
        warm = warm.min(world.timed(&["comments", "add", "ex-1", &text, "--offline"])?);
    }
    for run in 0..RUNS {
        world.forget("projection")?;
        let text = format!("cold write {run}");
        cold = cold.min(world.timed(&["comments", "add", "ex-1", &text, "--offline"])?);
    }
    fields.push(format!(
        "\"write_seconds\": {warm:.4}, \"cold_write_seconds\": {cold:.4}, "
    ));
    let [mut write, mut read, mut again] = [f64::INFINITY; 3];
    for run in 0..RUNS {
        world.bead(&["list", "--json"])?;
        let comment = |what: &str| -> Result<f64, Failure> {
            let text = format!("cycle {run}, {what}");
            world.timed(&["comments", "add", "ex-1", &text, "--offline"])
        };
        write = write.min(comment("after a read")?);
        read = read.min(world.timed(&["show", "ex-1", "--json"])?);
        comment("first")?;
        again = again.min(comment("after a write")?);
    }
    fields.push(format!(
        "\"write_after_read_seconds\": {write:.4}, \"read_after_write_seconds\": {read:.4}, \
         \"write_after_write_seconds\": {again:.4}, "
    ));
    fields.push(claimed_and_released(&world)?);
    world.without_remote()?;
    let mut alone = f64::INFINITY;
    for run in 0..RUNS {
        world.bead(&["list", "--json"])?;
        let text = format!("no remote {run}");
        alone = alone.min(world.timed(&["comments", "add", "ex-1", &text])?);
    }
    fields.push(format!("\"no_remote_write_seconds\": {alone:.4}, "));
    std::fs::remove_dir_all(&dir).map_err(|error| Failure::io("cannot remove", &dir, &error))?;
    let label = label.map_or_else(
        || format!("reads of {count} {}", shape.events()),
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, \"segments\": {}, \
         \"attempt_files\": {}, \"journal_bytes\": {}, \"projection_bytes\": {bytes}, \
         \"texts_bytes\": {texts}, \"profile\": {}, \"runs\": {RUNS}, \"first_seconds\": {first:.4}, \
         {}",
        json_string(&label),
        json_string(shape.name()),
        layout.segments,
        layout.attempts,
        layout.bytes,
        json_string(profile()),
        fields.concat(),
    ))
}

fn claimed_and_released(world: &World) -> Result<String, Failure> {
    let created = world.output(&["create", "claimed and released", "--json"], None)?;
    let key = (beadroll_core::json::from_text(&created).ok())
        .and_then(|value| {
            value
                .get("id")
                .and_then(|id| id.as_str())
                .map(str::to_owned)
        })
        .ok_or_else(|| Failure::Failed(format!("bead create printed no key: {created}")))?;
    let (mut claim, mut release) = (f64::INFINITY, f64::INFINITY);
    for _ in 0..RUNS {
        claim = claim.min(world.timed(&["claim", &key])?);
        release = release.min(world.timed(&["release", &key])?);
    }
    Ok(format!(
        "\"claim_seconds\": {claim:.4}, \"release_seconds\": {release:.4}, "
    ))
}
