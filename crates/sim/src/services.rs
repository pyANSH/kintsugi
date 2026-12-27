//! The outside world: a language model, a bank and a mail provider, and the wire formats they speak.
//!
//! They differ in what they promise about repeats, which is the whole point. The model just answers again,
//! differently. The bank remembers idempotency keys. The mail provider sends whatever it is told to, but can
//! fence off an old attempt. Every effect goes into one ledger, which the checkers audit.
use crate::op::{Micros, Service};
use crate::view::ServiceView;
use kintsugi_core::engine::{Epoch, RunId};
use kintsugi_core::rng::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub type Outcome = Result<String, String>;

/// One attempt at one step, as the worker sends it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCall {
    pub run: RunId,
    pub seq: u32,
    pub epoch: Epoch,
    pub attempt: u32,
    /// Idempotency key.
    pub key: String,
    /// `service:verb`, or `service:verb:label` where the label is for people only.
    pub step: String,
    pub input: String,
}

impl StepCall {
    /// Which service offers this step, if any.
    pub fn service(&self) -> Option<Service> {
        match self.step.split_once(':')?.0 {
            // Lookups are served next to the model: harmless to repeat, but free and always the same.
            "model" | "shop" | "web" => Some(Service::Model),
            "bank" => Some(Service::Bank),
            "mail" => Some(Service::Mail),
            _ => None,
        }
    }

    fn verb(&self) -> &str {
        self.step.split(':').nth(1).unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Step(StepCall),
    /// Refuse `key` from epochs below `epoch` from now on, and say whether it already happened.
    Fence {
        key: String,
        epoch: Epoch,
    },
    /// Only say whether it already happened. Not enough to retry safely; here for `ProbeWithoutFence`.
    Probe {
        key: String,
    },
}

impl Request {
    /// Where to send it. `None`: no service knows this step.
    pub fn service(&self) -> Option<Service> {
        match self {
            Request::Step(call) => call.service(),
            Request::Fence { .. } | Request::Probe { .. } => Some(Service::Mail),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// `retry`: a passing problem, another attempt may work.
    Step { result: Outcome, retry: bool, tokens: u64 },
    /// To `Fence` and `Probe`: the result of the attempt that took effect, if one did.
    Happened(Option<Outcome>),
    /// Connection refused: the request was not looked at, so nothing happened.
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub answer: Answer,
    /// From the arrival of the request to the departure of the answer. Effects happen on arrival.
    pub latency: Micros,
}

/// Something that changed the world, stamped with the attempt that caused it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effect {
    pub at: Micros,
    pub service: Service,
    pub run: RunId,
    pub seq: u32,
    pub epoch: Epoch,
    pub attempt: u32,
    pub key: String,
    /// For people: "129.00 from shop to customer:mara".
    pub what: String,
    /// What the caller was told, exactly.
    pub result: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Meter {
    calls: u64,
    effects: u64,
    absorbed: u64,
    duplicates: u64,
    down_until: Micros,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Services {
    model: Model,
    bank: Bank,
    mail: Mail,
    effects: Vec<Effect>,
    /// Indexed by `Service as usize`.
    meters: [Meter; 3],
    latency: Rng,
}

/// What a service did with a call.
struct Handled {
    result: Outcome,
    retry: bool,
    tokens: u64,
    /// Description of the effect, if there was one.
    effect: Option<String>,
    absorbed: bool,
}

impl Handled {
    fn plain(result: Outcome) -> Self {
        Handled { result, retry: false, tokens: 0, effect: None, absorbed: false }
    }
}

impl Services {
    pub fn new(mut rng: Rng) -> Self {
        Services {
            model: Model { rng: rng.split(), billed: 0 },
            bank: Bank::default(),
            mail: Mail::default(),
            effects: Vec::new(),
            meters: Default::default(),
            latency: rng.split(),
        }
    }

    /// The only way in. The caller delivers the answer after `latency`.
    pub fn call(&mut self, now: Micros, request: &Request) -> Response {
        let Some(service) = request.service() else {
            let result = Err("no service offers this step".to_string());
            return Response { answer: Answer::Step { result, retry: false, tokens: 0 }, latency: 0 };
        };
        if self.is_down(service, now) {
            return Response { answer: Answer::Down, latency: self.latency.range(300, 2_000) };
        }
        self.meters[service as usize].calls += 1;
        let answer = match request {
            Request::Step(call) => self.step(now, service, call),
            Request::Fence { key, epoch } => Answer::Happened(self.mail.fence(key, *epoch)),
            Request::Probe { key } => Answer::Happened(self.mail.happened(key)),
        };
        let thinking = matches!(&answer, Answer::Step { tokens: 1.., .. });
        let (lo, hi) = match service {
            Service::Model if thinking => (250_000, 1_500_000),
            Service::Model => (15_000, 80_000),
            Service::Bank => (20_000, 120_000),
            Service::Mail => (40_000, 250_000),
        };
        Response { answer, latency: self.latency.range(lo, hi) }
    }

    fn step(&mut self, now: Micros, service: Service, call: &StepCall) -> Answer {
        let Handled { result, retry, tokens, effect, absorbed } = match service {
            Service::Model => self.model.handle(call),
            Service::Bank => self.bank.handle(call),
            Service::Mail => self.mail.handle(call),
        };
        let meter = &mut self.meters[service as usize];
        meter.absorbed += absorbed as u64;
        if let (Some(what), Ok(result)) = (effect, &result) {
            meter.effects += 1;
            meter.duplicates += self.effects.iter().any(|e| (e.run, e.seq) == (call.run, call.seq)) as u64;
            self.effects.push(Effect {
                at: now,
                service,
                run: call.run,
                seq: call.seq,
                epoch: call.epoch,
                attempt: call.attempt,
                key: call.key.clone(),
                what,
                result: result.clone(),
            });
        }
        Answer::Step { result, retry, tokens }
    }

    /// Refuses connections until then. An outage already announced for longer stays as it is.
    pub fn take_down(&mut self, service: Service, until: Micros) {
        let meter = &mut self.meters[service as usize];
        meter.down_until = meter.down_until.max(until);
    }

    pub fn is_down(&self, service: Service, now: Micros) -> bool {
        now < self.meters[service as usize].down_until
    }

    /// Every effect so far, oldest first.
    pub fn effects(&self) -> &[Effect] {
        &self.effects
    }

    /// Model tokens charged so far, whether or not the answer reached a journal.
    pub fn tokens_billed(&self) -> u64 {
        self.model.billed
    }

    /// No money appeared or vanished: balances and open holds add up to what was paid in.
    pub fn money_conserved(&self) -> bool {
        self.bank.total() == self.bank.paid_in
    }

    pub fn view(&self, now: Micros) -> Vec<ServiceView> {
        [(Service::Model, "model"), (Service::Bank, "bank"), (Service::Mail, "mail")]
            .into_iter()
            .map(|(service, id)| {
                let Meter { calls, effects, absorbed, duplicates, .. } = self.meters[service as usize];
                ServiceView { id: id.into(), up: !self.is_down(service, now), calls, effects, absorbed, duplicates }
            })
            .collect()
    }
}

fn read<'a, T: Deserialize<'a>>(input: &'a str) -> Result<T, String> {
    serde_json::from_str(input).map_err(|e| format!("bad request: {e}"))
}

pub fn money(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

pub(crate) fn pick<'a>(rng: &mut Rng, from: &[&'a str]) -> &'a str {
    from[rng.range(0, from.len() as u64) as usize]
}

/// A generator that depends on `text` only (FNV-1a), for facts that never change.
fn facts(text: &str) -> Rng {
    Rng::new(text.bytes().fold(0xCBF2_9CE4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01B3)))
}

// ---------------------------------------------------------------------------------------------- catalogue

/// Answer to `shop:lookup`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub order: String,
    pub item: String,
    pub paid_cents: u64,
    pub days_ago: u64,
    pub refunded: bool,
}

/// Answer to `web:search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hits {
    pub hits: Vec<String>,
}

/// Orders are named `KZ-` and digits. Every such order exists.
pub fn order(id: &str) -> Option<Order> {
    let digits = id.strip_prefix("KZ-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    const ITEMS: [&str; 10] = [
        "raku tea bowl",
        "walnut desk lamp",
        "linen duvet cover",
        "cast iron kettle",
        "travel backpack",
        "wool blanket",
        "espresso grinder",
        "ceramic vase",
        "noise-cancelling headphones",
        "chef's knife",
    ];
    let mut rng = facts(id);
    Some(Order {
        order: id.into(),
        item: pick(&mut rng, &ITEMS).into(),
        paid_cents: rng.range(18, 330) * 100 + 90,
        days_ago: rng.range(2, 45),
        refunded: rng.chance(60_000),
    })
}

fn search(topic: &str) -> Hits {
    const SITES: [&str; 8] = [
        "magazine.example.org/queue",
        "papers.example.org/osd",
        "library.example.org/abs",
        "news.example.com/articles",
        "wiki.example.org/pages",
        "patterns.example.com/articles",
        "reports.example.org/analyses",
        "blog.example.com/posts",
    ];
    let mut rng = facts(topic);
    let count = if rng.chance(80_000) { 0 } else { rng.range(2, 6) };
    Hits { hits: (0..count).map(|_| format!("{}/{}", pick(&mut rng, &SITES), rng.range(1_000, 99_999))).collect() }
}

fn lookup(call: &StepCall) -> Outcome {
    let input: Value = read(&call.input)?;
    let field = |name: &str| input[name].as_str().ok_or(format!("bad request: `{name}` is missing"));
    match call.verb() {
        "lookup" => {
            let id = field("order")?;
            let found = order(id).ok_or_else(|| format!("there is no order {id}"))?;
            Ok(json!(found).to_string())
        }
        "search" => Ok(json!(search(field("topic")?)).to_string()),
        _ => Err(format!("nothing answers to {}", call.step)),
    }
}

// -------------------------------------------------------------------------------------------------- model

/// Answer to `model:decide`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub refund: bool,
    pub cents: u64,
    pub why: String,
}

/// Answer to `model:split`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topics {
    pub topics: Vec<String>,
}

/// Answer to every other `model:` step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Text {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Model {
    rng: Rng,
    billed: u64,
}

impl Model {
    fn handle(&mut self, call: &StepCall) -> Handled {
        if !call.step.starts_with("model:") {
            return Handled::plain(lookup(call));
        }
        if self.rng.chance(30_000) {
            return Handled { retry: true, ..Handled::plain(Err("the model is overloaded".into())) };
        }
        // A model makes something of any input, so fields that are missing are simply empty.
        let input = serde_json::from_str(&call.input).unwrap_or(Value::Null);
        let mut answer = self.answer(call.verb(), &input);
        // Every completion has its own id, so an answer that was asked for twice never looks the same.
        answer["id"] = format!("cmpl-{:08x}", self.rng.next_u64() as u32).into();
        let answer = answer.to_string();
        let tokens = (call.input.len() + answer.len()) as u64 / 4 + self.rng.range(180, 900);
        self.billed += tokens;
        Handled { tokens, ..Handled::plain(Ok(answer)) }
    }

    fn answer(&mut self, verb: &str, input: &Value) -> Value {
        let rng = &mut self.rng;
        let text = |name: &str| input[name].as_str().unwrap_or("this");
        let number = |name: &str| input[name].as_u64().unwrap_or(0);
        let text = match verb {
            "decide" => return json!(decide(rng, number("asked_cents"), number("days_ago"))),
            "split" => return json!(split(rng, text("question"))),
            "plan" => format!(
                "{} {} {}",
                pick(rng, &["Look the order up first.", "Start with the order.", "Check what was paid."]),
                pick(rng, &["Weigh the reason against the policy.", "See whether the complaint fits the item."]),
                pick(rng, &["Then settle and write back.", "Then decide and tell the customer."]),
            ),
            "read" => format!(
                "{}: {}",
                text("topic"),
                pick(rng, &["most sources agree", "two sources contradict each other", "good data, few conclusions"]),
            ),
            "check" => format!(
                "{}: {}",
                text("topic"),
                pick(
                    rng,
                    &[
                        "well supported, the numbers match across sources",
                        "plausible, but it rests on a single study",
                        "true for large teams, unclear for small ones",
                        "often repeated, rarely measured",
                    ]
                ),
            ),
            "summarize" => format!(
                "{} {} {}",
                text("question"),
                pick(rng, &["Short answer: yes, with care.", "It depends on scale.", "Mostly a question of cost."]),
                pick(
                    rng,
                    &[
                        "The evidence is solid where it was measured at all.",
                        "Start small, measure, then commit.",
                        "The strongest argument against it is the time it takes to learn.",
                    ]
                ),
            ),
            _ => pick(rng, &["Done.", "Here is a first draft.", "That looks right."]).to_string(),
        };
        json!(Text { text })
    }
}

fn decide(rng: &mut Rng, asked_cents: u64, days_ago: u64) -> Verdict {
    let in_time = days_ago <= 30;
    if !rng.chance(if in_time { 930_000 } else { 400_000 }) {
        let why = if in_time {
            pick(rng, &["the damage does not match the description", "the item shows normal wear"])
        } else {
            pick(rng, &["the 30 day window has passed", "the request came too late"])
        };
        return Verdict { refund: false, cents: 0, why: why.into() };
    }
    let (percent, whys): (u64, &[&str]) = match rng.range(0, 10) {
        0..=6 => (100, &["the item arrived unusable", "the customer is right, we sent the wrong thing"]),
        7..=8 => (80, &["it still works, the finish is damaged", "minor damage, most of the price back"]),
        _ => (50, &["the customer keeps the item at half the price", "both sides carry half"]),
    };
    Verdict { refund: true, cents: asked_cents / 100 * percent, why: pick(rng, whys).into() }
}

fn split(rng: &mut Rng, question: &str) -> Topics {
    let mut angles = vec!["costs", "failure stories", "measured results", "alternatives", "history", "who disagrees"];
    let subject = question.trim_end_matches('?');
    let topics = (0..3).map(|_| {
        let angle = angles.swap_remove(rng.range(0, angles.len() as u64) as usize);
        format!("{subject}: {angle}")
    });
    Topics { topics: topics.collect() }
}

// --------------------------------------------------------------------------------------------------- bank

/// `bank:transfer` and `bank:hold`. A hold sets the money aside for `to` until it is paid or released.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transfer {
    pub from: String,
    pub to: String,
    pub cents: u64,
    pub memo: String,
}

/// `bank:pay`: hands all the holds over and takes a fee, or does nothing at all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payment {
    pub holds: BTreeSet<String>,
    pub from: String,
    pub fee_to: String,
    pub fee_cents: u64,
}

/// `bank:release`: gives the money back to whoever it was held from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub hold: String,
}

/// Answer to every `bank:` step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
}

/// What an account holds when the bank first hears of it.
pub fn opening_balance(account: &str) -> u64 {
    match account {
        "shop" => 100_000_000,
        "airline" | "hotel" | "agency" => 0,
        _ => facts(account).range(400, 2_400) * 100,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Bank {
    accounts: BTreeMap<String, u64>,
    /// Open holds only; a hold that is paid or released is gone.
    holds: BTreeMap<String, Transfer>,
    /// First request and first answer per idempotency key.
    seen: BTreeMap<String, (String, Outcome)>,
    paid_in: u64,
    last_id: u64,
}

impl Bank {
    fn handle(&mut self, call: &StepCall) -> Handled {
        let request = format!("{} {}", call.step, call.input);
        if let Some((first, answer)) = self.seen.get(&call.key) {
            return if *first == request {
                Handled { absorbed: true, ..Handled::plain(answer.clone()) }
            } else {
                Handled::plain(Err(format!("key {} was used for a different request", call.key)))
            };
        }
        let id = format!("B{}", self.last_id + 1);
        let (effect, result) = match self.execute(call.verb(), &call.input, &id) {
            Ok(what) => {
                self.last_id += 1;
                (Some(what), Ok(json!(Receipt { id }).to_string()))
            }
            Err(why) => (None, Err(why)),
        };
        self.seen.insert(call.key.clone(), (request, result.clone()));
        Handled { effect, ..Handled::plain(result) }
    }

    /// All or nothing: every check comes before the first change. Returns a description of the effect.
    fn execute(&mut self, verb: &str, input: &str, id: &str) -> Result<String, String> {
        match verb {
            "transfer" => {
                let t: Transfer = read(input)?;
                if t.cents == 0 {
                    return Err("the amount must be more than zero".into());
                }
                self.withdraw(&t.from, t.cents)?;
                *self.account(&t.to) += t.cents;
                Ok(format!("{} from {} to {}", money(t.cents), t.from, t.to))
            }
            "hold" => {
                let t: Transfer = read(input)?;
                if t.cents == 0 {
                    return Err("the amount must be more than zero".into());
                }
                self.withdraw(&t.from, t.cents)?;
                let what = format!("{} of {} held for {}", money(t.cents), t.from, t.to);
                self.holds.insert(id.into(), t);
                Ok(what)
            }
            "pay" => {
                let p: Payment = read(input)?;
                let mine = |id: &&String| self.holds.get(*id).is_none_or(|h| h.from != p.from);
                if let Some(id) = p.holds.iter().find(mine) {
                    return Err(format!("{} has no open hold {id}", p.from));
                }
                self.withdraw(&p.from, p.fee_cents)?;
                *self.account(&p.fee_to) += p.fee_cents;
                let mut total = p.fee_cents;
                for id in &p.holds {
                    if let Some(hold) = self.holds.remove(id) {
                        *self.account(&hold.to) += hold.cents;
                        total += hold.cents;
                    }
                }
                Ok(format!("{} paid by {}", money(total), p.from))
            }
            "release" => {
                let r: Release = read(input)?;
                let hold = self.holds.remove(&r.hold).ok_or_else(|| format!("no open hold {}", r.hold))?;
                *self.account(&hold.from) += hold.cents;
                Ok(format!("{} released to {}", money(hold.cents), hold.from))
            }
            _ => Err(format!("the bank does not offer {verb}")),
        }
    }

    fn account(&mut self, name: &str) -> &mut u64 {
        self.accounts.entry(name.into()).or_insert_with(|| {
            let balance = opening_balance(name);
            self.paid_in += balance;
            balance
        })
    }

    fn withdraw(&mut self, name: &str, cents: u64) -> Result<(), String> {
        let balance = self.account(name);
        *balance = balance
            .checked_sub(cents)
            .ok_or_else(|| format!("{name} has {}, not {}", money(*balance), money(cents)))?;
        Ok(())
    }

    fn total(&self) -> u64 {
        self.accounts.values().sum::<u64>() + self.holds.values().map(|h| h.cents).sum::<u64>()
    }
}

// --------------------------------------------------------------------------------------------------- mail

/// Any `mail:` step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Letter {
    pub to: String,
    pub subject: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Mail {
    /// What went out, in order: key and result.
    outbox: Vec<(String, String)>,
    /// Lowest epoch still accepted, per key.
    fences: BTreeMap<String, Epoch>,
}

impl Mail {
    /// Sends, even if it has sent the same thing before. Only a fence stops it.
    fn handle(&mut self, call: &StepCall) -> Handled {
        if self.fences.get(&call.key).is_some_and(|&lowest| call.epoch < lowest) {
            let refused = format!("{} is fenced: epoch {} is too old", call.key, call.epoch);
            return Handled { absorbed: true, ..Handled::plain(Err(refused)) };
        }
        let letter: Letter = match read(&call.input) {
            Ok(letter) => letter,
            Err(why) => return Handled::plain(Err(why)),
        };
        let result = json!({ "message": format!("M{}", self.outbox.len() + 1) }).to_string();
        self.outbox.push((call.key.clone(), result.clone()));
        Handled { effect: Some(format!("\"{}\" to {}", letter.subject, letter.to)), ..Handled::plain(Ok(result)) }
    }

    fn happened(&self, key: &str) -> Option<Outcome> {
        self.outbox.iter().find(|(k, _)| k == key).map(|(_, result)| Ok(result.clone()))
    }

    /// Fence first, then look: whatever is not in the outbox now can no longer get there from an old epoch.
    fn fence(&mut self, key: &str, epoch: Epoch) -> Option<Outcome> {
        let lowest = self.fences.entry(key.into()).or_default();
        *lowest = epoch.max(*lowest);
        self.happened(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> Services {
        Services::new(Rng::new(7))
    }

    fn call(step: &str, key: &str, input: Value) -> StepCall {
        let (run, seq) = key.trim_start_matches('r').split_once("/s").unwrap();
        StepCall {
            run: run.parse().unwrap(),
            seq: seq.parse().unwrap(),
            epoch: 1,
            attempt: 1,
            key: key.into(),
            step: step.into(),
            input: input.to_string(),
        }
    }

    fn send(services: &mut Services, call: &StepCall) -> Outcome {
        match services.call(0, &Request::Step(call.clone())).answer {
            Answer::Step { result, .. } => result,
            other => panic!("{other:?}"),
        }
    }

    fn fence(services: &mut Services, key: &str, epoch: Epoch) -> Option<Outcome> {
        match services.call(0, &Request::Fence { key: key.into(), epoch }).answer {
            Answer::Happened(result) => result,
            other => panic!("{other:?}"),
        }
    }

    fn id(outcome: Outcome) -> String {
        read::<Receipt>(&outcome.unwrap()).unwrap().id
    }

    fn transfer(to: &str, cents: u64) -> Value {
        json!(Transfer { from: "shop".into(), to: to.into(), cents, memo: String::new() })
    }

    fn letter() -> Value {
        json!(Letter { to: "mara@example.com".into(), subject: "Refund".into(), text: "Done".into() })
    }

    fn counts(services: &Services, id: &str) -> (u64, u64, u64) {
        let view = services.view(0).into_iter().find(|s| s.id == id).unwrap();
        (view.effects, view.absorbed, view.duplicates)
    }

    #[test]
    fn the_bank_moves_money_once_per_key() {
        let mut s = world();
        let first = call("bank:transfer", "r1/s2", transfer("mara", 500));
        let answer = send(&mut s, &first);
        assert_eq!(send(&mut s, &StepCall { epoch: 2, attempt: 2, ..first.clone() }), answer);
        assert_eq!(s.bank.accounts["mara"], opening_balance("mara") + 500);
        assert_eq!(counts(&s, "bank"), (1, 1, 0));

        let other = StepCall { input: transfer("mara", 900).to_string(), ..first.clone() };
        assert!(send(&mut s, &other).unwrap_err().contains("different request"));

        send(&mut s, &StepCall { key: "fresh".into(), ..first }).unwrap();
        assert_eq!(counts(&s, "bank"), (2, 1, 1), "a fresh key defeats the bank, and the ledger shows it");
        assert!(s.money_conserved());
    }

    #[test]
    fn the_bank_remembers_refusals_too() {
        let mut s = world();
        let broke = json!(Transfer { from: "airline".into(), to: "shop".into(), cents: 1, memo: String::new() });
        let refused = call("bank:transfer", "r1/s0", broke);
        let why = send(&mut s, &refused).unwrap_err();
        send(&mut s, &call("bank:transfer", "r2/s0", transfer("airline", 100))).unwrap();
        assert_eq!(send(&mut s, &refused), Err(why));
        assert_eq!(s.effects().len(), 1);
    }

    #[test]
    fn holds_are_paid_together_or_released() {
        let mut s = world();
        let purse = opening_balance("trip");
        let hold = |to: &str, cents| json!(Transfer { from: "trip".into(), to: to.into(), cents, memo: "".into() });
        let flight = id(send(&mut s, &call("bank:hold:flight", "r1/s0", hold("airline", 20_000))));
        let hotel = id(send(&mut s, &call("bank:hold:hotel", "r1/s1", hold("hotel", 10_000))));
        assert_ne!(flight, hotel);
        assert_eq!(s.bank.accounts["trip"], purse - 30_000);

        let pay = |holds: [&str; 2], fee_cents| {
            let holds = holds.map(String::from).into();
            json!(Payment { holds, from: "trip".into(), fee_to: "agency".into(), fee_cents })
        };
        let before = s.bank.accounts.clone();
        send(&mut s, &call("bank:pay", "r1/s2", pay([&flight, "B99"], 5))).unwrap_err();
        send(&mut s, &call("bank:pay", "r1/s3", pay([&flight, &hotel], purse))).unwrap_err();
        assert_eq!(s.bank.accounts["trip"], before["trip"]);
        assert_eq!(s.bank.holds.len(), 2, "a payment that fails leaves every hold open");

        send(&mut s, &call("bank:release:hotel", "r1/s4", json!(Release { hold: hotel.clone() }))).unwrap();
        send(&mut s, &call("bank:release:hotel", "r1/s5", json!(Release { hold: hotel }))).unwrap_err();
        send(&mut s, &call("bank:pay", "r1/s6", pay([&flight, &flight], 700))).unwrap();
        assert_eq!(s.bank.accounts["airline"], 20_000);
        assert_eq!(s.bank.accounts["trip"], purse - 20_700);
        assert!(s.bank.holds.is_empty() && s.money_conserved());
    }

    #[test]
    fn mail_repeats_itself_unless_fenced() {
        let mut s = world();
        let old = call("mail:receipt", "r1/s4", letter());
        let first = send(&mut s, &old);
        assert_ne!(send(&mut s, &old), first);
        assert_eq!(counts(&s, "mail"), (2, 0, 1));
        assert_eq!(fence(&mut s, "r1/s4", 2), Some(first), "the first one is the one that counts");
        send(&mut s, &old).unwrap_err();
        assert_eq!(counts(&s, "mail"), (2, 1, 1));
    }

    #[test]
    fn a_fence_stops_a_zombie_and_lets_the_new_owner_through() {
        let mut s = world();
        let zombie = call("mail:receipt", "r1/s4", letter());
        assert_eq!(fence(&mut s, "r1/s4", 3), None);
        assert_eq!(fence(&mut s, "r1/s4", 2), None, "a late, older fence does not lower it");
        send(&mut s, &StepCall { epoch: 2, ..zombie.clone() }).unwrap_err();
        send(&mut s, &StepCall { epoch: 3, ..zombie.clone() }).unwrap();
        send(&mut s, &StepCall { key: "r1/s5".into(), ..zombie }).unwrap();

        let probe = Request::Probe { key: "r9/s0".into() };
        assert_eq!(s.call(0, &probe).answer, Answer::Happened(None));
        send(&mut s, &call("mail:receipt", "r9/s0", letter())).unwrap();
    }

    #[test]
    fn the_model_never_answers_the_same_twice_and_charges_each_time() {
        let mut s = world();
        let ask = call("model:decide", "r1/s1", json!({ "asked_cents": 5_000, "days_ago": 3 }));
        let mut answers = BTreeSet::new();
        let mut total = 0;
        for _ in 0..200 {
            let Answer::Step { result, retry, tokens } = s.call(0, &Request::Step(ask.clone())).answer else {
                panic!("the model is up");
            };
            total += tokens;
            match result {
                Ok(text) => {
                    let verdict: Verdict = read(&text).unwrap();
                    assert!(verdict.cents <= 5_000 && verdict.refund == (verdict.cents > 0));
                    assert!(answers.insert(text) && tokens > 0 && !retry);
                }
                Err(_) => assert!(retry && tokens == 0),
            }
        }
        assert!((180..200).contains(&answers.len()), "{} answers", answers.len());
        assert_eq!(s.tokens_billed(), total);
        assert!(s.effects().is_empty());
    }

    #[test]
    fn lookups_are_facts() {
        let mut s = world();
        let ask = call("shop:lookup", "r1/s1", json!({ "order": "KZ-1042" }));
        let answer = send(&mut s, &ask);
        assert_eq!(send(&mut s, &ask), answer);
        assert_eq!(read::<Order>(&answer.unwrap()).unwrap(), order("KZ-1042").unwrap());
        assert_eq!(s.tokens_billed(), 0);
        for bad in ["KZ-", "KZ-1O42", "1042", ""] {
            assert_eq!(order(bad), None);
        }
    }

    #[test]
    fn a_service_that_is_down_does_nothing() {
        let mut s = world();
        s.take_down(Service::Bank, 1_000);
        s.take_down(Service::Bank, 500);
        let pay = Request::Step(call("bank:transfer", "r1/s0", transfer("mara", 500)));
        assert_eq!(s.call(999, &pay).answer, Answer::Down);
        assert!(s.effects().is_empty() && !s.view(999)[1].up && s.view(999)[2].up);
        assert!(matches!(s.call(1_000, &pay).answer, Answer::Step { result: Ok(_), .. }));
        assert_eq!(s.effects()[0].at, 1_000);
    }

    #[test]
    fn bad_requests_get_an_error() {
        let mut s = world();
        for step in ["bank:transfer", "bank:pay", "bank:mint", "bank", "mail:receipt", "shop:lookup", "fax:send"] {
            for input in [json!(null), json!({}), json!({ "from": 1 }), transfer("mara", 0)] {
                let key = format!("r{}/s0", s.meters[1].calls);
                send(&mut s, &call(step, &key, input)).unwrap_err();
            }
        }
        assert!(s.effects().is_empty() && s.money_conserved());
    }

    #[test]
    fn same_seed_same_world() {
        let run = || {
            let mut s = world();
            for i in 0..50 {
                for step in ["model:plan", "model:split", "web:search", "bank:transfer", "mail:x"] {
                    s.call(i, &Request::Step(call(step, &format!("r{i}/s1"), letter())));
                }
            }
            s
        };
        let s = run();
        assert_eq!(s, run());
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Services>(&json).unwrap(), s);
    }
}
