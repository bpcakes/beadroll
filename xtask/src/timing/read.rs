use super::history::{ROTATE_BYTES, Shape};
use super::world::{RUNS, World, offline_comment, profile};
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
    let (dir, world, layout) = World::populated("read", count, shape, ROTATE_BYTES)?;
    world.bead(&["sync"])?;
    world.forget("projection")?;
    let first = world.timed(&["list", "--json"])?;
    let bytes = world.stored_bytes("projection")?;
    let texts = world.stored_bytes("projection-texts")?;
    let mut fields = Vec::new();
    for (name, args) in READS {
        fields.push(warm_and_cold(&world, name, |_, _| world.timed(args))?);
    }
    fields.push(warm_and_cold(&world, "write", |what, run| {
        world.timed(&offline_comment(&format!("{what} {run}")))
    })?);
    let [mut write, mut read, mut again] = [f64::INFINITY; 3];
    for run in 0..RUNS {
        world.bead(&["list", "--json"])?;
        let comment = |what: &str| -> Result<f64, Failure> {
            let text = format!("cycle {run}, {what}");
            world.timed(&offline_comment(&text))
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
    super::remove_scratch(&dir)?;
    let label = shape.label("reads", count, label);
    let layout = layout.json_fields();
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, {layout}, \"projection_bytes\": {bytes}, \
         \"texts_bytes\": {texts}, \"profile\": {}, \"runs\": {RUNS}, \"first_seconds\": {first:.4}, \
         {}",
        json_string(&label),
        json_string(shape.name()),
        json_string(profile()),
        fields.concat(),
    ))
}

fn warm_and_cold(
    world: &World,
    name: &str,
    timed: impl Fn(&str, usize) -> Result<f64, Failure>,
) -> Result<String, Failure> {
    let (mut warm, mut cold) = (f64::INFINITY, f64::INFINITY);
    for run in 0..RUNS {
        warm = warm.min(timed(name, run)?);
    }
    let cold_name = format!("cold {name}");
    for run in 0..RUNS {
        world.forget("projection")?;
        cold = cold.min(timed(&cold_name, run)?);
    }
    Ok(format!(
        "\"{name}_seconds\": {warm:.4}, \"cold_{name}_seconds\": {cold:.4}, "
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
