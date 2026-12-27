//! The torture test believes the ledger, so the ledger is tested on its own first.
use kintsugi_node::ledger::{
    serve, Audit, Event, Fence, FenceReply, Ledger, Mail, MailReply, Opening, Refusal, Transfer, TransferReply,
};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

fn fresh(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_file(&path);
    path
}

fn opening(account: &str, cents: u64) -> Opening {
    Opening { account: account.into(), cents }
}

fn transfer(key: &str, from: &str, to: &str, cents: u64) -> Transfer {
    Transfer { key: key.into(), from: from.into(), to: to.into(), cents }
}

fn mail(key: &str, epoch: u64) -> Mail {
    Mail { key: key.into(), epoch, to: "ada".into(), body: "Your refund is on its way.\n".into() }
}

fn fence(key: &str, epoch: u64) -> Fence {
    Fence { key: key.into(), epoch }
}

fn transfers(audit: &Audit) -> usize {
    audit.lines.iter().filter(|l| matches!(l.event, Event::Transfer { result: Ok(_), .. })).count()
}

#[test]
fn a_key_moves_money_once_and_keeps_its_first_answer() {
    let path = fresh("bank");
    let mut ledger = Ledger::open(&path).unwrap();
    ledger.open_account(opening("shop", 100)).unwrap();
    ledger.open_account(opening("shop", 100)).unwrap();
    assert_eq!(ledger.open_account(opening("shop", 101)), Err(Refusal::Invalid("the account exists")));
    assert!(matches!(ledger.open_account(opening("mint", u64::MAX)), Err(Refusal::Invalid(_))));

    let first = ledger.transfer(transfer("a", "shop", "ada", 70)).unwrap();
    assert_eq!(first, TransferReply { result: Ok("t2".into()), replayed: false });
    let refused = ledger.transfer(transfer("b", "shop", "ada", 70)).unwrap();
    assert_eq!(refused.result, Err("insufficient funds".into()));
    ledger.transfer(transfer("c", "ada", "shop", 70)).unwrap();
    assert_eq!(ledger.transfer(transfer("d", "nobody", "shop", 0)).unwrap().result, Err("no such account".into()));
    assert!(matches!(ledger.transfer(transfer("a", "shop", "ada", 71)), Err(Refusal::Invalid(_))));
    assert!(matches!(ledger.transfer(transfer("", "shop", "ada", 1)), Err(Refusal::Invalid(_))));

    // Refusals are answers too: there is money again, but `b` stays refused, also after a restart.
    let before = ledger.audit().unwrap();
    for _ in 0..2 {
        for (key, answer) in [("a", &first), ("b", &refused)] {
            let again = ledger.transfer(transfer(key, "shop", "ada", 70)).unwrap();
            assert_eq!(again, TransferReply { replayed: true, ..answer.clone() });
        }
        drop(ledger);
        ledger = Ledger::open(&path).unwrap();
        assert_eq!(ledger.audit().unwrap(), before);
    }
    assert_eq!(before.balances, [("ada".into(), 0), ("shop".into(), 100)].into());
}

#[test]
fn mail_repeats_itself_until_it_is_fenced() {
    let path = fresh("mail");
    let mut ledger = Ledger::open(&path).unwrap();
    assert_eq!(ledger.send(mail("a", 1)).unwrap().id, "m1");
    assert_eq!(ledger.send(mail("a", 1)).unwrap().id, "m2");

    let sent = FenceReply { happened: Some("m1".into()) };
    assert_eq!(ledger.fence(fence("a", 2)).unwrap(), sent);
    assert_eq!(ledger.fence(fence("a", 2)).unwrap(), sent);
    assert_eq!(ledger.fence(fence("b", 2)).unwrap(), FenceReply { happened: None });
    drop(ledger);

    let mut ledger = Ledger::open(&path).unwrap();
    for key in ["a", "b"] {
        assert_eq!(ledger.send(mail(key, 1)), Err(Refusal::Fenced { by: 2 }));
        assert_eq!(ledger.fence(fence(key, 1)), Err(Refusal::Fenced { by: 2 }));
    }
    assert_eq!(ledger.send(mail("b", 2)).unwrap().id, "m5");
    assert_eq!(ledger.audit().unwrap().lines.len(), 5);
}

#[test]
fn a_torn_line_is_cut_and_a_damaged_one_refused() {
    let path = fresh("damage");
    let mut ledger = Ledger::open(&path).unwrap();
    ledger.open_account(opening("shop", 100)).unwrap();
    ledger.transfer(transfer("a", "shop", "ada", 1)).unwrap();
    ledger.send(mail("b", 1)).unwrap();
    assert!(Ledger::open(&path).is_err(), "two ledgers on one file");
    drop(ledger);

    let whole = fs::read(&path).unwrap();
    for cut in 0..=whole.len() {
        fs::write(&path, &whole[..cut]).unwrap();
        let mut ledger = Ledger::open(&path).unwrap();
        let lines = whole[..cut].iter().filter(|&&b| b == b'\n').count();
        assert_eq!(ledger.audit().unwrap().lines.len(), lines, "cut at {cut}");
        assert_eq!(ledger.send(mail("c", 1)).unwrap().id, format!("m{}", lines + 1));
    }
    for bit in 0..whole.len() * 8 {
        let mut bad = whole.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        fs::write(&path, bad).unwrap();
        assert!(Ledger::open(&path).is_err(), "bit {bit} went unnoticed");
    }
    // Whole lines gone from the middle.
    let lines: Vec<_> = whole.split_inclusive(|&b| b == b'\n').collect();
    fs::write(&path, [lines[0], lines[2]].concat()).unwrap();
    assert!(Ledger::open(&path).is_err());
}

const TOKEN: &str = "secret";

struct Service {
    url: String,
    http: Client,
}

impl Service {
    async fn start(path: &Path) -> Service {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let ledger = Ledger::open(path).unwrap();
        tokio::spawn(async { panic!("{}", serve(listener, ledger, TOKEN, 0).await) });
        Service { url, http: Client::new() }
    }

    async fn post(&self, path: &str, body: &impl Serialize) -> reqwest::Response {
        self.http.post(format!("{}{path}", self.url)).bearer_auth(TOKEN).json(body).send().await.unwrap()
    }

    async fn audit(&self) -> Audit {
        self.http.get(format!("{}/audit", self.url)).bearer_auth(TOKEN).send().await.unwrap().json().await.unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_over_http() {
    let service = Service::start(&fresh("http")).await;
    assert_eq!(service.post("/bank/open", &opening("shop", 1000)).await.status(), StatusCode::OK);

    let mut storm = JoinSet::new();
    for i in 0..60 {
        let request = service.http.post(format!("{}/bank/transfer", service.url)).bearer_auth(TOKEN);
        let order = transfer(&format!("k{}", i % 3), "shop", "ada", 10);
        storm.spawn(async move { request.json(&order).send().await.unwrap().json::<TransferReply>().await.unwrap() });
    }
    let replies = storm.join_all().await;
    assert_eq!(replies.iter().filter(|r| !r.replayed).count(), 3);

    let sent: MailReply = service.post("/mail/send", &mail("m", 1)).await.json().await.unwrap();
    let fenced: FenceReply = service.post("/mail/fence", &fence("m", 2)).await.json().await.unwrap();
    assert_eq!(fenced.happened, Some(sent.id));
    assert_eq!(service.post("/mail/send", &mail("m", 1)).await.status(), StatusCode::CONFLICT);
    let contradiction = service.post("/bank/transfer", &transfer("k0", "shop", "ada", 11)).await;
    assert_eq!(contradiction.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // The worker of another cluster, whose first step has the same key as ours.
    for request in [service.http.post(format!("{}/bank/transfer", service.url)), service.http.get(&service.url)] {
        let stranger = request.bearer_auth("other").json(&transfer("k0", "shop", "ada", 10)).send().await.unwrap();
        assert_eq!(stranger.status(), StatusCode::UNAUTHORIZED);
    }

    let audit = service.audit().await;
    assert_eq!((transfers(&audit), audit.absorbed, audit.absorbed_mail), (3, 58, 1));
    assert_eq!(audit.balances, [("ada".into(), 30), ("shop".into(), 970)].into());
}

/// A caller that hangs up at a random moment leaves a transfer that happened or did not, never half of one, and
/// asking again settles it.
#[tokio::test(flavor = "multi_thread")]
async fn callers_that_hang_up_do_no_harm() {
    let service = Service::start(&fresh("hang_up")).await;
    service.post("/bank/open", &opening("shop", 1000)).await;
    for i in 0..40u64 {
        let order = transfer(&format!("k{i}"), "shop", "ada", 1);
        let patience = Duration::from_micros(i * 200);
        let _ = tokio::time::timeout(patience, service.post("/bank/transfer", &order)).await;
        let reply: TransferReply = service.post("/bank/transfer", &order).await.json().await.unwrap();
        assert!(reply.result.is_ok());
    }
    let audit = service.audit().await;
    assert_eq!((transfers(&audit), audit.balances["ada"]), (40, 40));
}

// Not beside tests that start processes: a child has the locks of its parent until it becomes another program.
#[test]
fn a_forgetful_ledger_pays_twice_and_an_honest_one_does_not() {
    let balance = |mut ledger: Ledger| {
        ledger.open_account(opening("shop", 100)).unwrap();
        ledger.transfer(transfer("k", "shop", "ada", 10)).unwrap();
        ledger.transfer(transfer("k", "shop", "ada", 10)).unwrap();
        ledger.audit().unwrap().balances["ada"]
    };
    assert_eq!(balance(Ledger::open(fresh("honest-ledger")).unwrap()), 10);
    let forgetful = fresh("forgetful-ledger");
    assert_eq!(balance(Ledger::open_forgetful(&forgetful).unwrap()), 20);
    // It reads its own file back, which an honest ledger refuses.
    Ledger::open_forgetful(&forgetful).unwrap();
    assert!(Ledger::open(&forgetful).is_err());
}
