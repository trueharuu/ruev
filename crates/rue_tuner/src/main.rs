//! Headless solo measurement and weight tuning harness.

//! Run the beam-search bot over seeded games without the fumen/finesse
//! output of `rue_solo`, and parallelize runs across worker processes.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use clap::Parser;
use clap::Subcommand;
use rue_core::board::Board;
use rue_core::buffer::Buffer;
use rue_core::game::Game;
use rue_core::game::QUEUE_SIZE;
use rue_core::game::garbage::GarbageQueue;
use rue_core::game::ruleset::SEASON_2;
use rue_core::piece::Piece;
use rue_core::rng::Rng;
use rue_core::rule::DEFAULT;
use rue_core::rule::Rule;
use rue_core::spin::Spin;
use rue_eval::simple::Simple;
use rue_search::BeamSearch;
use rue_search::SearchConfig;
use serde::Deserialize;
use serde::Serialize;

const RULE: Rule = Rule {
    // spins: Spins::Stupid,
    ..DEFAULT
};

const BEAM_WIDTH: usize = 500;
const DEPTH: usize = 7;
const FUTILITY_DELTA: f32 = 15.0;
const SAFETY: f64 = 0.85;
const MAX_DEPTH_FACTOR: f32 = 2.45;

#[derive(Serialize, Deserialize)]
struct RunOutcome {
    seed: i32,
    pieces: u32,
    attack: u32,
    app: f64,
    tspin_rate: f64,
    quad_rate: f64,
    died: bool,
}

#[derive(Parser)]
#[command(name = "rue_tuner")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one measurement over a seed list.
    Run {
        /// Seed list: comma-separated values or `a..b` ranges, each range
        /// exclusive of its end, e.g. `1..11,20`.
        #[arg(long)]
        seeds: String,

        /// Stop each game after this many placements.
        #[arg(short, long, default_value_t = 500)]
        pieces: usize,

        /// JSON file of `Simple` weights; missing fields use the defaults.
        #[arg(long)]
        weights: Option<PathBuf>,

        /// Override the search-side cumulative attack weight.
        #[arg(long)]
        attack_weight: Option<f32>,

        /// Write the result array to this path instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Split one measurement across worker processes and merge the results.
    Batch {
        /// Seed list: comma-separated values or `a..b` ranges.
        #[arg(long)]
        seeds: String,

        /// Stop each game after this many placements.
        #[arg(short, long, default_value_t = 500)]
        pieces: usize,

        /// JSON file of `Simple` weights; missing fields use the defaults.
        #[arg(long)]
        weights: Option<PathBuf>,

        /// Override the search-side cumulative attack weight.
        #[arg(long)]
        attack_weight: Option<f32>,

        /// Number of worker processes. Each runs with `RAYON_NUM_THREADS=1`.
        #[arg(long, default_value_t = 1)]
        workers: usize,

        /// Write the merged result array to this path instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Run {
            seeds,
            pieces,
            weights,
            attack_weight,
            out,
        } => {
            let outcomes = measure(&seeds, pieces, weights, attack_weight);
            emit(&outcomes, out.as_ref());
        }
        Cmd::Batch {
            seeds,
            pieces,
            weights,
            attack_weight,
            workers,
            out,
        } => {
            let outcomes = match batch(&seeds, pieces, weights.as_ref(), attack_weight, workers) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("batch failed: {e}");
                    std::process::exit(1);
                }
            };
            emit(&outcomes, out.as_ref());
        }
    }
}

fn measure(
    seeds_spec: &str,
    pieces: usize,
    weights: Option<PathBuf>,
    attack_weight: Option<f32>,
) -> Vec<RunOutcome> {
    let seeds = match parse_seeds(seeds_spec) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("bad seed list: {e}");
            std::process::exit(1);
        }
    };
    let model = load_model(weights);
    seeds
        .into_iter()
        .map(|seed| run_one(seed, &model, pieces, attack_weight.unwrap_or(0.5)))
        .collect()
}

fn batch(
    seeds_spec: &str,
    pieces: usize,
    weights: Option<&PathBuf>,
    attack_weight: Option<f32>,
    workers: usize,
) -> Result<Vec<RunOutcome>, String> {
    let seeds = parse_seeds(seeds_spec)?;
    if seeds.is_empty() {
        return Ok(Vec::new());
    }
    let workers = workers.max(1).min(seeds.len());

    let dir = env::temp_dir().join(format!("rue_tuner_{}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

    let mut handles = Vec::new();
    for (w, slice) in chunks(&seeds, workers).into_iter().enumerate() {
        let part = dir.join(format!("part-{w}.json"));
        let list = slice
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.arg("run")
            .arg("--seeds")
            .arg(&list)
            .arg("--pieces")
            .arg(pieces.to_string())
            .arg("--out")
            .arg(&part)
            .env("RAYON_NUM_THREADS", "1");
        if let Some(w) = weights {
            cmd.arg("--weights").arg(w);
        }
        if let Some(a) = attack_weight {
            cmd.arg("--attack-weight").arg(a.to_string());
        }
        handles.push((slice, part, cmd.spawn()));
    }

    let mut outcomes = Vec::new();
    for (slice, part, child) in handles {
        let child = child.map_err(|e| format!("spawn worker: {e}"))?;
        let output = child.wait_with_output().map_err(|e| format!("wait: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "worker for seeds {slice:?} failed: {}",
                output.status
            ));
        }
        let data = fs::read(&part).map_err(|e| format!("read {}: {e}", part.display()))?;
        let mut worker_outcomes: Vec<RunOutcome> =
            serde_json::from_slice(&data).map_err(|e| format!("parse {}: {e}", part.display()))?;
        outcomes.append(&mut worker_outcomes);
    }
    fs::remove_dir_all(&dir).ok();
    outcomes.sort_by_key(|o| o.seed);
    Ok(outcomes)
}

fn chunks(seeds: &[i32], workers: usize) -> Vec<Vec<i32>> {
    let per = seeds.len().div_ceil(workers);
    seeds.chunks(per).map(ToOwned::to_owned).collect()
}

fn emit(outcomes: &[RunOutcome], out: Option<&PathBuf>) {
    let json = serde_json::to_string(outcomes).expect("serialize outcomes");
    match out {
        Some(path) => fs::write(path, json).expect("write outcome file"),
        None => println!("{json}"),
    }
}

fn load_model(weights: Option<PathBuf>) -> Simple {
    let Some(path) = weights else {
        return Simple::default();
    };
    let data = fs::read(path).expect("read weights file");
    serde_json::from_slice(&data).expect("parse weights file")
}

fn parse_seeds(spec: &str) -> Result<Vec<i32>, String> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once("..") {
            let a: i32 = a
                .trim()
                .parse()
                .map_err(|_| format!("bad range start `{a}`"))?;
            let b: i32 = b
                .trim()
                .parse()
                .map_err(|_| format!("bad range end `{b}`"))?;
            if a >= b {
                return Err(format!("empty range `{a}..{b}`"));
            }
            out.extend(a..b);
        } else {
            let v: i32 = part.parse().map_err(|_| format!("bad seed `{part}`"))?;
            out.push(v);
        }
    }
    if out.is_empty() {
        return Err("empty seed list".into());
    }
    Ok(out)
}

/// Runs one seeded game and returns the measurement. Deterministic: the
/// search has no time budget, so the same seed reproduces the same moves.
fn run_one(seed: i32, model: &Simple, pieces: usize, attack_weight: f32) -> RunOutcome {
    let mut search: BeamSearch<8, RULE, Simple> = BeamSearch::new(
        model,
        SearchConfig {
            beam_width: BEAM_WIDTH,
            depth: DEPTH,
            futility_delta: FUTILITY_DELTA,
            time_budget: None,
            budget_safety: SAFETY,
            attack_weight,
            max_depth_factor: MAX_DEPTH_FACTOR,
        },
    );

    let mut game = Game::<8, DEFAULT> {
        rng: Rng::new_seeded(seed),
        grng: Rng::new_seeded(seed.wrapping_add(1)),
        board: Board::empty(),
        queue: Buffer::new(),
        hold: None,
        combo: None,
        b2b: None,
        garbage_queue: GarbageQueue::new(),
        ruleset: SEASON_2,
    };
    fill(&mut game.queue, &mut game.rng, DEPTH / 7 + 1);

    let mut placed = 0u32;
    let mut attack_total = 0u32;
    let mut t_pieces = 0u32;
    let mut t_spins = 0u32;
    let mut i_pieces = 0u32;
    let mut quads = 0u32;
    let mut died = false;

    loop {
        if placed as usize >= pieces {
            break;
        }
        let Some(result) = search.find_best_move(&game) else {
            died = true;
            break;
        };
        let best = result.best_move;
        let attack = game.advance(&best);
        placed += 1;
        attack_total += attack.outgoing();
        if best.piece() == Piece::T {
            t_pieces += 1;
            if best.spin() != Spin::None && attack.line_clears > 0 {
                t_spins += 1;
            }
        } else if best.piece() == Piece::I {
            i_pieces += 1;
        }
        if attack.line_clears >= 4 {
            quads += 1;
        }
        if game.queue.len() <= 14 {
            fill(&mut game.queue, &mut game.rng, 2);
        }
    }

    let app = if placed == 0 {
        0.0
    } else {
        f64::from(attack_total) / f64::from(placed)
    };
    RunOutcome {
        seed,
        pieces: placed,
        attack: attack_total,
        app,
        tspin_rate: efficiency(t_spins, t_pieces),
        quad_rate: efficiency(quads, i_pieces),
        died,
    }
}

/// Returns the ratio of `num` to `den`, 0 when the denominator is 0.
fn efficiency(num: u32, den: u32) -> f64 {
    if den == 0 {
        0.0
    } else {
        f64::from(num) / f64::from(den)
    }
}

/// Appends `bags` full 7-bags to the queue.
fn fill(queue: &mut Buffer<Piece, { QUEUE_SIZE }>, rng: &mut Rng, bags: usize) {
    for _ in 0..bags {
        let mut bag = Piece::ALL;
        rng.shuffle_array(&mut bag);
        for piece in bag {
            queue.push(piece);
        }
    }
}
