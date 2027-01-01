use crate::{
  Frame,
  activity::{Activity, now_ms},
};
use std::{
  collections::{HashMap, VecDeque},
  path::PathBuf,
  sync::Arc,
  time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokn_session_sdk::{Client, Event, Events, SessionActivityFilter, SessionContext, SessionQuery, UpdateLevel};

pub const SESSION_LIMIT: usize = 128;

struct Observed {
  context: Arc<SessionContext>,
  activity: Activity,
  touched: i64,
  since: i64,
}

struct Monitor {
  client: Client,
  frames: mpsc::Sender<Frame>,
  sessions: HashMap<String, Observed>,
  retired: VecDeque<(String, i64)>,
  since: i64,
}

impl Monitor {
  fn retire(&mut self, key: &str) {
    if let Some(session) = self.sessions.remove(key) {
      // Discard the heavy state but retain a per-key watermark. Changing
      // another session must not suppress a prompt already in the event queue.
      self.retired.push_front((key.to_owned(), session.touched));
      self.retired.truncate(SESSION_LIMIT);
    }
  }

  async fn refresh(&mut self, key: String) -> Result<(), tokn_session_sdk::Error> {
    let session = self.client.session_by_key(&key);
    if !self.sessions.contains_key(&key) {
      let context = Arc::new(session.context().await?);
      if self.sessions.len() == SESSION_LIMIT
        && let Some(oldest) = self
          .sessions
          .iter()
          .min_by_key(|(_, value)| value.touched)
          .map(|(key, _)| key.clone())
      {
        self.retire(&oldest);
      }
      let since = self
        .retired
        .iter()
        .position(|(retired, _)| retired == &key)
        .and_then(|index| self.retired.remove(index))
        .map_or(self.since, |(_, touched)| self.since.max(touched));
      self.sessions.insert(
        key.clone(),
        Observed {
          context,
          activity: Activity::default(),
          touched: since,
          since,
        },
      );
    }
    let observed = self.sessions.get_mut(&key).unwrap();
    let view = session.read_window(UpdateLevel::All, None).await?;
    observed.touched = now_ms();
    let events = observed
      .activity
      .update(&view, observed.since, observed.context.started_at.as_deref());
    for event in events {
      let frame = Frame::Activity {
        session_key: key.clone(),
        session: observed.context.clone(),
        event,
      };
      if self.frames.send(frame).await.is_err() {
        break;
      }
    }
    Ok(())
  }

  async fn observe(&mut self, key: String) {
    if let Err(error) = self.refresh(key).await {
      eprintln!("Could not refresh pet activity: {error}");
    }
  }

  async fn follow(mut self, mut events: Events) -> Result<(), tokn_session_sdk::Error> {
    // Subscribe before seeding. Already running agents can be shown without
    // delivering a single old message to a worker.
    for activity in [SessionActivityFilter::NeedsInput, SessionActivityFilter::Running] {
      let query = SessionQuery {
        activity,
        ..Default::default()
      };
      let page = self.client.list_sessions(&query, None, 24).await?;
      for summary in page.sessions {
        if !self.sessions.contains_key(&summary.session_key) {
          self.observe(summary.session_key).await;
        }
      }
    }
    while let Some(event) = events.next().await? {
      match event {
        Event::SessionNotification(notice) if notice.removed => {
          self.retire(&notice.session_key);
        }
        Event::SessionNotification(notice) => {
          if !self.sessions.contains_key(&notice.session_key)
            && !notice.is_running
            && notice
              .updated_at_ms
              .is_none_or(|updated| updated < self.since.saturating_sub(1000))
          {
            continue;
          }
          self.observe(notice.session_key).await;
        }
        Event::HistoryChanged { session_key }
        | Event::HistoryReset {
          session_key: Some(session_key),
        } if self.sessions.contains_key(&session_key) => {
          self.observe(session_key).await;
        }
        Event::HistoryReset { session_key: None } => {
          // A sibling may own index updates. Its daemon sends a catalog-wide
          // reset instead of individual notifications on each index commit.
          let page = self
            .client
            .list_sessions(&SessionQuery::default(), None, SESSION_LIMIT)
            .await?;
          let mut keys = self.sessions.keys().cloned().collect::<Vec<_>>();
          for row in page.sessions {
            if !self.sessions.contains_key(&row.session_key)
              && (row.is_running || row.updated_at_ms.is_some_and(|time| time >= self.since))
            {
              keys.push(row.session_key);
            }
          }
          for key in keys {
            self.observe(key).await;
          }
        }
        _ => {}
      }
    }
    Ok(())
  }
}

async fn subscribe(client: &Client) -> Result<Events, String> {
  let mut stream = client.events().await.map_err(|error| error.to_string())?;
  match stream.next().await {
    Ok(Some(Event::Ready)) => Ok(stream),
    Err(error) => Err(error.to_string()),
    _ => Err("The daemon did not start its event stream".into()),
  }
}

pub async fn run(
  cli: PathBuf,
  current: watch::Sender<Option<Client>>,
  frames: mpsc::Sender<Frame>,
) -> Result<(), String> {
  let mut client = Client::connect_or_start(&cli).await.map_err(|e| e.to_string())?;
  let mut stream = subscribe(&client).await?;
  loop {
    let since = now_ms();
    current.send_replace(Some(client.clone()));
    if frames.send(Frame::Ready).await.is_err() {
      return Ok(());
    }
    let monitor = Monitor {
      client,
      frames: frames.clone(),
      sessions: HashMap::new(),
      retired: VecDeque::new(),
      since,
    };
    if let Err(error) = monitor.follow(stream).await {
      eprintln!("Pet lost its daemon stream: {error}");
    }
    current.send_replace(None);
    if frames.send(Frame::Disconnected).await.is_err() {
      return Ok(());
    }
    // Reconnect passively. A stopped daemon stays stopped until a user starts
    // it, and a replacement stream establishes a new silent baseline.
    let mut delay = Duration::from_millis(250);
    (client, stream) = loop {
      tokio::time::sleep(delay).await;
      if let Ok(Some(next)) = Client::connect().await
        && let Ok(events) = subscribe(&next).await
      {
        break (next, events);
      }
      delay = (delay * 2).min(Duration::from_secs(5));
    };
  }
}
