//! Host-wide round robin for independent conversation workers. Every MCP
//! process competes on the same short election, never on a provider call.
use super::*;
use pons_platform::private;
use std::time::{Duration, Instant, SystemTime};

const LIMIT: usize = 6;
const MAX_TICKETS: usize = 64;

#[derive(Serialize, Deserialize)]
struct Ticket {
    slot: usize,
    owner: String,
    starting: bool,
    // Older clients only refresh the gate when they reach the front.
    #[serde(default)]
    pulses: bool,
    // Only the oldest waiter in a chat can be parked. Its own next poll
    // clears this flag. A released lock removes the marker with the ticket.
    #[serde(default)]
    parked: bool,
}

// Keep parked tickets in rotation order so new arrivals cannot get ahead
// of a resumed chat. A later sibling must not use its place while it sleeps.
fn eligible(queue: &[Ticket]) -> impl Iterator<Item = &Ticket> {
    let mut parked = std::collections::HashSet::new();
    queue.iter().filter(move |t| {
        if t.parked {
            parked.insert(&t.owner);
        }
        !t.starting && (parked.is_empty() || !parked.contains(&t.owner))
    })
}

fn elect(queue: &mut [Ticket], slot: usize, live: impl FnOnce() -> usize) -> bool {
    if eligible(queue).next().map(|t| t.slot) != Some(slot)
        || queue.iter().filter(|t| t.starting).count() + live() >= LIMIT
    {
        return false;
    }
    let winner = queue.iter_mut().find(|t| t.slot == slot).unwrap();
    winner.starting = true;
    let owner = winner.owner.clone();
    // Stable partition preserves FIFO within each conversation.
    queue.sort_by_key(|t| t.owner == owner);
    true
}

const STALL: Duration = Duration::from_secs(3);

struct Claim {
    slot: usize,
    lock: fs::File,
    observed: Option<(usize, SystemTime, Instant)>,
    sample: Option<(Instant, Vec<(usize, SystemTime)>)>,
}

impl Claim {
    // Compare pulses for equality only. Measure inactivity on our own
    // monotonic clock, never by subtracting timestamps from wall time.
    fn stalled(&mut self, head: usize, pulse: SystemTime, now: Instant) -> bool {
        if let Some((slot, last, since)) = self.observed
            && slot == head
            && last == pulse
        {
            return now.duration_since(since) >= STALL;
        }
        self.sample = None;
        self.observed = Some((head, pulse, now));
        false
    }
}

// Sample only the first waiter of each conversation. A responsive sibling
// cannot bypass an earlier ticket. Stop at our own group or a legacy client.
fn prefix(dir: &Path, queue: &[Ticket], owner: &str) -> std::io::Result<Vec<(usize, SystemTime)>> {
    let mut seen = std::collections::HashSet::new();
    let mut sample = Vec::new();
    for t in eligible(queue) {
        if !seen.insert(&t.owner) || seen.len() == 1 {
            continue;
        }
        if t.owner == owner || !t.pulses {
            break;
        }
        let pulse = fs::metadata(dir.join(format!("ticket-{}", t.slot)))?.modified()?;
        sample.push((t.slot, pulse));
    }
    Ok(sample)
}

fn poll(
    dir: &Path,
    owner: &str,
    claim: &mut Option<Claim>,
    live: impl FnOnce() -> usize,
) -> std::io::Result<bool> {
    let gate = private::append(&dir.join("gate"))?;
    match gate.try_lock() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    let path = dir.join("queue.json");
    let queue: Vec<Ticket> = match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let open = |slot| private::append(&dir.join(format!("ticket-{slot}")));
    // A live waiter ahead of us makes election impossible. Probe just
    // that ticket instead of locking every file on every follower poll.
    // Arrivals, the head and anyone observing a dead head still reap all
    // tickets under the gate before allocating or counting capacity.
    let mut stalled = None;
    let mut skipped = Vec::new();
    if let Some(waiter) = claim.as_ref() {
        waiter.lock.set_modified(SystemTime::now())?;
    }
    if let Some(waiter) = claim.as_mut()
        // Resuming and followers of parked tickets must reap dead locks:
        // a cancelled parked ticket immediately frees its next sibling.
        && !queue.iter().any(|t| t.parked && t.owner == owner)
        && let Some(head) = eligible(&queue).next()
        && head.slot != waiter.slot
    {
        match open(head.slot)?.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => {
                if head.owner == owner {
                    return Ok(false);
                }
                let now = Instant::now();
                let stale = waiter.stalled(head.slot, gate.metadata()?.modified()?, now);
                // Avoid scanning the prefix during normal head turnover.
                if !stale {
                    if waiter.sample.is_none()
                        && let Some((_, _, since)) = waiter.observed
                        && now.duration_since(since) >= Duration::from_millis(375)
                    {
                        waiter.sample = Some((Instant::now(), prefix(dir, &queue, owner)?));
                    }
                    return Ok(false);
                }
                if let Some((when, sample)) = &waiter.sample {
                    if now.duration_since(*when) < STALL {
                        return Ok(false);
                    }
                    for (before, after) in sample.iter().zip(prefix(dir, &queue, owner)?) {
                        if *before != after {
                            break;
                        }
                        skipped.push(after.0);
                    }
                }
                stalled = Some(head.slot);
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    let before = queue.len();
    let mut active = Vec::new();
    for ticket in queue {
        // The OS releases tickets on cancellation or process exit. Reap
        // before reusing a number, while no new claimant can enter.
        match open(ticket.slot)?.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => active.push(ticket),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    let mut changed = before != active.len();
    if claim.is_none() {
        let slot = (0..MAX_TICKETS)
            .find(|s| !active.iter().any(|t| t.slot == *s))
            .ok_or_else(|| std::io::Error::other("host worker queue full"))?;
        let file = open(slot)?;
        file.try_lock()?;
        *claim = Some(Claim {
            slot,
            lock: file,
            observed: None,
            sample: None,
        });
        active.push(Ticket {
            slot,
            owner: owner.into(),
            starting: false,
            pulses: true,
            parked: false,
        });
        changed = true;
    }
    let waiter = claim.as_mut().unwrap();
    waiter.observed = None;
    waiter.sample = None;
    for t in &mut active {
        if t.slot == waiter.slot && t.parked {
            t.parked = false;
            changed = true;
        }
    }
    let first = eligible(&active).next().map(|t| t.slot);
    if let Some(head) = first {
        if head == waiter.slot {
            // Only the head pulses under the gate. No queue rewrite or
            // additional lock is needed while all slots are occupied.
            gate.set_modified(SystemTime::now())?;
        } else if stalled == Some(head) {
            // Keep the lock and FIFO position within this conversation.
            // A suspended client must still win an election on resuming.
            for t in &mut active {
                if t.pulses && (t.slot == head || skipped.contains(&t.slot)) {
                    t.parked = true;
                }
            }
            let paused: Vec<_> = active
                .iter()
                .filter(|t| t.slot == head || skipped.contains(&t.slot))
                .map(|t| t.owner.clone())
                .collect();
            active.sort_by_key(|t| paused.contains(&t.owner));
            changed = true;
        }
    }
    let won = elect(&mut active, waiter.slot, live);
    if changed || won {
        let tmp = dir.join("queue.tmp");
        private::write(&tmp, serde_json::to_vec(&active)?)?;
        fs::rename(tmp, path)?;
    }
    Ok(won)
}

pub(super) async fn acquire(
    root: &Path,
    valid: impl Fn() -> Result<(), String>,
) -> Result<fs::File, String> {
    let dir = registry::pons_home().join("threads/scheduler");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let owner = fingerprint(&root_string(root));
    let mut claim = None;
    let start = Instant::now();
    loop {
        valid()?;
        if start.elapsed() >= Duration::from_secs(30) {
            return Err("host worker capacity still busy. Retry after a worker finishes".into());
        }
        if poll(&dir, &owner, &mut claim, || {
            agents::occupied_conversation_slots(LIMIT)
        })
        .map_err(|e| format!("worker scheduling unavailable: {e}"))?
        {
            return Ok(claim.unwrap().lock);
        }
        tokio::time::sleep(Duration::from_millis(125)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn suspended_head_yields_without_losing_its_ticket_or_sibling_order() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut claims = [None, None, None];
        for (i, owner) in ["a", "a", "b"].iter().enumerate() {
            until(|| {
                assert!(!poll(dir, owner, &mut claims[i], || LIMIT).unwrap());
                claims[i].is_some()
            });
        }
        let follower = claims[2].as_mut().unwrap();
        let now = Instant::now();
        let pulse = fs::metadata(dir.join("gate")).unwrap().modified().unwrap();
        assert!(!follower.stalled(0, pulse, now - STALL));
        assert!(!follower.stalled(0, pulse + STALL, now));
        assert!(!follower.stalled(0, pulse, now - STALL));
        until(|| poll(dir, "b", &mut claims[2], || LIMIT - 1).unwrap());
        assert!(!poll(dir, "a", &mut claims[1], || 0).unwrap());
        assert!(!poll(dir, "a", &mut claims[0], || LIMIT - 1).unwrap());
        claims[2] = None;
        until(|| poll(dir, "a", &mut claims[0], || LIMIT - 1).unwrap());
        claims[0] = None;
        until(|| poll(dir, "a", &mut claims[1], || LIMIT - 1).unwrap());
    }

    #[test]
    fn parked_chat_yields_multiple_rounds_until_resume_or_exit() {
        for resume in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let mut claims = [None, None, None, None];
            for (i, owner) in ["a", "a", "b", "b"].iter().enumerate() {
                until(|| {
                    assert!(!poll(dir, owner, &mut claims[i], || LIMIT).unwrap());
                    claims[i].is_some()
                });
            }
            let pulse = fs::metadata(dir.join("gate")).unwrap().modified().unwrap();
            claims[2].as_mut().unwrap().observed = Some((0, pulse, Instant::now() - STALL));
            until(|| poll(dir, "b", &mut claims[2], || LIMIT - 1).unwrap());
            assert!(!poll(dir, "b", &mut claims[3], || LIMIT - 1).unwrap());
            claims[2] = None;
            assert!(!poll(dir, "a", &mut claims[1], || 0).unwrap());
            // A second round must not require a new three-second timeout.
            until(|| poll(dir, "b", &mut claims[3], || LIMIT - 1).unwrap());
            claims[3] = None;
            if resume {
                until(|| poll(dir, "a", &mut claims[0], || LIMIT - 1).unwrap());
            }
            claims[0] = None;
            until(|| poll(dir, "a", &mut claims[1], || LIMIT - 1).unwrap());
        }
    }

    #[test]
    fn only_the_unresponsive_prefix_yields_together() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut claims = [None, None, None, None, None, None];
        for (i, owner) in ["a", "b", "b", "c", "d", "e"].iter().enumerate() {
            until(|| {
                assert!(!poll(dir, owner, &mut claims[i], || LIMIT).unwrap());
                claims[i].is_some()
            });
        }
        let read = || {
            serde_json::from_slice::<Vec<Ticket>>(&fs::read(dir.join("queue.json")).unwrap())
                .unwrap()
        };
        let mut queue = read();
        queue[3].pulses = false;
        assert_eq!(prefix(dir, &queue, "e").unwrap().len(), 1);
        let pulse = fs::metadata(dir.join("gate")).unwrap().modified().unwrap();
        let now = Instant::now();
        let sample = prefix(dir, &read(), "e").unwrap();
        assert_eq!(sample.len(), 3);
        // C is still responsive. D must not be moved ahead of it or behind E.
        claims[3]
            .as_ref()
            .unwrap()
            .lock
            .set_modified(sample[1].1 + STALL)
            .unwrap();
        let last = claims[5].as_mut().unwrap();
        last.observed = Some((0, pulse, now - STALL));
        last.sample = Some((now - STALL, sample));
        until(|| {
            assert!(!poll(dir, "e", &mut claims[5], || 0).unwrap());
            read()[0].slot == 3
        });
        assert_eq!(
            read().iter().map(|t| t.slot).collect::<Vec<_>>(),
            [3, 4, 5, 0, 1, 2]
        );
        until(|| poll(dir, "c", &mut claims[3], || 0).unwrap());
    }

    #[test]
    fn round_robin_and_dead_waiters_across_independent_file_handles() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut claims = [None, None, None, None, None];
        for (i, owner) in ["a", "a", "cancel", "b", "b"].iter().enumerate() {
            until(|| {
                assert!(!poll(dir, owner, &mut claims[i], || LIMIT).unwrap());
                claims[i].is_some()
            });
        }
        claims[2] = None;
        for (i, owner) in [(0, "a"), (3, "b"), (1, "a"), (4, "b")] {
            until(|| poll(dir, owner, &mut claims[i], || LIMIT - 1).unwrap());
            until(|| {
                assert!(!poll(dir, "c", &mut claims[2], || LIMIT - 1).unwrap());
                claims[2].is_some()
            });
            claims[2] = None;
            claims[i] = None;
        }
    }

    // A busy gate returns false even before a ticket is registered.
    // Follow the same polling contract as acquire, with a bounded deadline.
    fn until(mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn saturated_waiters_preserve_fifo_after_the_head_exits() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let owners: Vec<_> = (0..MAX_TICKETS)
            .map(|i| fingerprint(&(i / 4).to_string()))
            .collect();
        let mut claims = Vec::new();
        for owner in &owners {
            let mut claim = None;
            until(|| {
                assert!(!poll(dir, owner, &mut claim, || LIMIT).unwrap());
                claim.is_some()
            });
            claims.push(claim);
        }
        let mut overflow = None;
        until(|| match poll(dir, "overflow", &mut overflow, || LIMIT) {
            Ok(false) if overflow.is_none() => false,
            Err(e) if e.to_string() == "host worker queue full" => true,
            other => panic!("unexpected overflow result: {other:?}"),
        });
        let start = Instant::now();
        for i in 1..MAX_TICKETS {
            assert!(!poll(dir, &owners[i], &mut claims[i], || panic!("not the head")).unwrap());
        }
        eprintln!("saturated follower pass {:?}", start.elapsed());
        // Simulate a process exit. The next ticket in that chat wins,
        // then the next chat gets a turn before the third sibling.
        claims[0] = None;
        until(|| poll(dir, &owners[1], &mut claims[1], || LIMIT - 1).unwrap());
        assert!(!poll(dir, &owners[4], &mut claims[4], || LIMIT - 1).unwrap());
        claims[1] = None;
        assert!(!poll(dir, &owners[2], &mut claims[2], || 0).unwrap());
        until(|| poll(dir, &owners[4], &mut claims[4], || LIMIT - 1).unwrap());
    }
}
