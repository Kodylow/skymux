//! How many people have to share before what SkyMux learns can be trusted?
//!
//! Runs the relay's real decisions on made-up people. Each world has a hidden best value for every
//! setting. Results scatter as much as in `field_trial`, where the connections are real.

use clap::Parser;
use skymux_proto::learning::{Note, Reach, Speed, TrialResult};
use skymux_proto::tuning::{Changes, Setting};
use skymux_service::learning::{Coach, Decision, Rules};

#[derive(Parser)]
struct Options {
    /// People who share, for each run
    #[arg(long, default_value = "10,30,100,300,1000,3000", value_delimiter = ',')]
    people: Vec<usize>,
    #[arg(long, default_value_t = 90)]
    days: u32,
    /// Comparisons that one person's device makes on an average day
    #[arg(long, default_value_t = 4.0)]
    per_day: f64,
    /// Standard deviation of the results on one network
    #[arg(long, default_value_t = 0.25)]
    noise: f64,
    /// What the best settings would gain, as a logarithm. 0 is a world where every change does harm
    #[arg(long, default_value_t = 0.15)]
    possible: f64,
    #[arg(long, default_value_t = 20)]
    worlds: u64,
    /// People among them who always claim that the new settings are far better
    #[arg(long, default_value_t = 0)]
    liars: usize,
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// From a normal distribution.
    fn normal(&mut self) -> f64 {
        let radius = (-2.0 * (1.0 - self.roll()).ln()).sqrt();
        radius * (std::f64::consts::TAU * self.roll()).cos()
    }
}

/// How much slower pages are than with the best settings, for one distance to the relay.
struct World {
    best: [f64; Setting::ALL.len()],
    weight: [f64; Setting::ALL.len()],
}

impl World {
    fn new(possible: f64, dice: &mut Dice) -> Self {
        let place = |setting: Setting, value: f64| {
            let limits = setting.limits();
            (value - limits.lowest) / (limits.highest - limits.lowest)
        };
        let usual = Setting::ALL.map(|s| place(s, s.limits().usual));
        let best = usual.map(|u| if possible > 0.0 { dice.roll() } else { u });
        // A few settings matter much more than the rest.
        let mut weight = usual.map(|_| (dice.roll() * 4.0).exp());
        let lost: f64 = (0..usual.len())
            .map(|i| weight[i] * (usual[i] - best[i]).powi(2))
            .sum();
        for w in &mut weight {
            *w *= if possible > 0.0 {
                possible / lost
            } else {
                0.01
            };
        }
        Self { best, weight }
    }

    fn loss(&self, changes: &Changes) -> f64 {
        let parts = Setting::ALL.iter().enumerate().map(|(i, setting)| {
            let limits = setting.limits();
            let at = (changes.get(*setting) - limits.lowest) / (limits.highest - limits.lowest);
            self.weight[i] * (at - self.best[i]).powi(2)
        });
        parts.sum()
    }
}

#[derive(Default)]
struct Outcome {
    first_gain_day: Vec<f64>,
    gain: [f64; 3],
    kept: u32,
    kept_wrongly: u32,
    taken_back: u32,
    worst: f64,
}

fn run(opts: &Options, people: usize, seed: u64, out: &mut Outcome) {
    let mut dice = Dice(seed);
    let rules = Rules::default();
    // Everyone here is at the same distance. Four distances need this many people each.
    let reach = Reach::Regional;
    let world = World::new(opts.possible, &mut dice);
    let usual = world.loss(&Changes::default());
    // Not every network gains the same.
    let taste: Vec<f64> = (0..people).map(|_| 1.0 + 0.5 * dice.normal()).collect();
    let mut coach = Coach::default();
    coach.plan(&mut || dice.roll());
    let comparisons = (people as f64 * opts.per_day * f64::from(opts.days)) as u64;
    let mut lesson = coach.lesson(&rules, 0, 0);
    let mut seen = 0;
    let mut first = None;
    let marks = [comparisons / 9, comparisons / 3, comparisons - 1];
    for i in 0..comparisons {
        let person = (dice.roll() * people as f64) as usize;
        let trials: Vec<_> = lesson.trials.iter().filter(|t| t.reach == reach).collect();
        let at = (dice.roll() * trials.len() as f64) as usize;
        let trial = trials[at];
        if dice.roll() < trial.share {
            let gain = (world.loss(&trial.old) - world.loss(&trial.new)) * taste[person];
            let result = TrialResult {
                trial: trial.id,
                gain: if person < opts.liars {
                    1.0
                } else {
                    (gain + opts.noise * dice.normal()).clamp(-1.0, 1.0)
                },
                speed: Speed::Unknown,
            };
            let name = person.to_string();
            if coach.learn(&name, &Note::Trial(result), &rules, i, &mut || dice.roll()) {
                lesson = coach.lesson(&rules, i, 0);
            }
            // Only the last few hundred events are kept, so look at each as it comes.
            if let Some(event) = coach.events().last().filter(|e| e.at == i && i != seen) {
                seen = i;
                let real = world.loss(&event.old) - world.loss(&event.new);
                match event.decision {
                    Decision::Kept => {
                        out.kept += 1;
                        out.kept_wrongly += u32::from(real < 0.0);
                        first.get_or_insert(i as f64 / people as f64 / opts.per_day);
                    }
                    Decision::TakenBack => out.taken_back += 1,
                    Decision::Dropped | Decision::Checked => {}
                }
                out.worst = out.worst.min(usual - world.loss(&coach.best(reach)));
            }
        }
        if let Some(mark) = marks.iter().position(|m| *m == i) {
            out.gain[mark] += usual - world.loss(&coach.best(reach));
        }
    }
    out.first_gain_day.push(first.unwrap_or(f64::INFINITY));
}

fn main() {
    let opts = Options::parse();
    println!(
        "possible {:.0}%, noise {}, {} comparisons a day each, {} worlds",
        (opts.possible.exp() - 1.0) * 100.0,
        opts.noise,
        opts.per_day,
        opts.worlds
    );
    println!("people | first gain (day, median) | gain after {}, {}, {} days | kept | of these wrong | taken back | worst", opts.days / 9, opts.days / 3, opts.days);
    for &people in &opts.people {
        let mut out = Outcome::default();
        for seed in 0..opts.worlds {
            run(&opts, people, seed * 7919 + people as u64, &mut out);
        }
        out.first_gain_day.sort_by(f64::total_cmp);
        let percent = |gain: f64| ((gain).exp() - 1.0) * 100.0;
        let gains = out.gain.map(|g| percent(g / opts.worlds as f64));
        println!(
            "{people:6} | {:8.1} | {:5.1}% {:5.1}% {:5.1}% | {} | {} | {} | {:.1}%",
            out.first_gain_day[out.first_gain_day.len() / 2],
            gains[0],
            gains[1],
            gains[2],
            out.kept,
            out.kept_wrongly,
            out.taken_back,
            percent(out.worst),
        );
    }
}
