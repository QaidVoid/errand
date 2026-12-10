//! Tests for reaching the head's memory across a link.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{HeadMemory, Memory, MemoryAnswer, MemoryAsk, SendAsk};
use crate::memory::store::{MemoryStore, Scope};

type Sent = Arc<Mutex<Vec<(u64, MemoryAsk)>>>;

fn recording() -> (Sent, SendAsk) {
    let sent: Sent = Arc::default();
    let into = Arc::clone(&sent);
    let asker: SendAsk = Box::new(move |nonce, ask| {
        into.lock().expect("sent").push((nonce, ask));
        Ok(())
    });
    (sent, asker)
}

async fn first_nonce(sent: &Sent) -> u64 {
    loop {
        if let Some((nonce, _)) = sent.lock().expect("sent").first() {
            return *nonce;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn an_answer_reaches_the_ask_it_names() {
    let head = Arc::new(HeadMemory::default());
    let (sent, asker) = recording();
    head.attach(1, asker);
    let memory = Memory::Head(Arc::clone(&head));

    let asking = tokio::spawn(async move { memory.display_name("u1").await });
    let nonce = first_nonce(&sent).await;
    assert_eq!(
        sent.lock().expect("sent")[0].1,
        MemoryAsk::DisplayName {
            user_id: "u1".to_owned()
        }
    );
    assert!(!head.answered(nonce + 1, MemoryAnswer::Name(None)));
    assert!(head.answered(nonce, MemoryAnswer::Name(Some("Ajam".to_owned()))));

    assert_eq!(
        asking.await.expect("the ask ran"),
        Ok(Some("Ajam".to_owned()))
    );
}

#[tokio::test]
async fn with_no_head_an_ask_fails_at_once() {
    let memory = Memory::Head(Arc::new(HeadMemory::default()));
    let failed = memory.render("u1", 100).await.expect_err("no head");
    assert!(failed.contains("no head is linked"), "{failed}");
}

#[tokio::test]
async fn a_closed_link_fails_what_waited_on_it() {
    let head = Arc::new(HeadMemory::default());
    let (sent, asker) = recording();
    head.attach(1, asker);
    let memory = Memory::Head(Arc::clone(&head));

    let asking = tokio::spawn(async move { memory.forget(Scope::User, "u1").await });
    first_nonce(&sent).await;
    head.detach(1);

    let failed = asking.await.expect("the ask ran").expect_err("closed");
    assert!(failed.contains("closed before it answered"), "{failed}");
}

#[tokio::test]
async fn closing_a_replaced_link_leaves_the_new_one() {
    let head = Arc::new(HeadMemory::default());
    let (_, old) = recording();
    head.attach(1, old);
    let (sent, new) = recording();
    head.attach(2, new);
    head.detach(1);
    let memory = Memory::Head(Arc::clone(&head));

    let asking = tokio::spawn(async move { memory.render_project("p", 100).await });
    let nonce = first_nonce(&sent).await;
    head.answered(nonce, MemoryAnswer::Text("known".to_owned()));

    assert_eq!(asking.await.expect("the ask ran"), Ok("known".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn a_head_that_never_answers_is_given_up_on() {
    let head = Arc::new(HeadMemory::default());
    let (sent, asker) = recording();
    head.attach(1, asker);
    let memory = Memory::Head(Arc::clone(&head));

    let asking = tokio::spawn(async move { memory.facts_for(Scope::User, "u1", 10).await });
    let nonce = first_nonce(&sent).await;
    tokio::time::advance(Duration::from_secs(11)).await;

    let failed = asking.await.expect("the ask ran").expect_err("timed out");
    assert!(failed.contains("did not answer"), "{failed}");
    assert!(!head.answered(nonce, MemoryAnswer::Facts(Vec::new())));
}

#[tokio::test]
async fn a_store_failure_reads_as_one() {
    let head = Arc::new(HeadMemory::default());
    let (sent, asker) = recording();
    head.attach(1, asker);
    let memory = Memory::Head(Arc::clone(&head));

    let asking = tokio::spawn(async move { memory.remember_user("u1", "A", 0).await });
    let nonce = first_nonce(&sent).await;
    head.answered(nonce, MemoryAnswer::Failed("disk full".to_owned()));

    assert_eq!(
        asking.await.expect("the ask ran"),
        Err("disk full".to_owned())
    );
}

#[tokio::test]
async fn the_head_answers_from_its_store_what_a_local_one_would() {
    let store = Arc::new(MemoryStore::open(":memory:").expect("a store"));
    let local = Memory::Local(Arc::clone(&store));
    local
        .remember(Scope::User, "u1", "likes tea", "s1", 1)
        .await
        .expect("stored");

    let asked = MemoryAsk::Search {
        scope: Scope::User,
        subject: "u1".to_owned(),
        query: "tea".to_owned(),
        limit: 10,
    };
    let wire = serde_json::to_string(&asked).expect("the ask serializes");
    let back: MemoryAsk = serde_json::from_str(&wire).expect("the ask deserializes");
    let MemoryAnswer::Facts(facts) = super::answer(&store, back) else {
        panic!("a search answers with facts");
    };
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].fact, "likes tea");
}
