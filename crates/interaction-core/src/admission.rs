//! Provider-neutral message/control admission, receipts, and transition fencing.
mod journal;

use crate::managed_sessions::{Admission, DeliveryError, ModelInputDisposition};
pub use crate::managed_sessions::{MAX_INPUT_LENGTH, validate_image_ids};
use crate::{HiddenTools, InteractionResponse, ReceiptAdmission, ReceiptError, ReceiptLedger};
use journal::{JournalError, MessageReceiptJournal};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
  collections::{HashMap, HashSet},
  future::Future,
  path::PathBuf,
  sync::{Arc, Mutex},
};
use tokio::sync::watch;

pub fn validate_request(request: &mut SubmitSessionInputRequest) -> Result<(), String> {
  uuid::Uuid::parse_str(&request.request_id).map_err(|_| "Invalid message request ID")?;
  crate::managed_sessions::validate_message(&request.text, !request.image_ids.is_empty())?;
  request
    .hidden_tools
    .validate_delivery(request.delivery)
    .map_err(|error| error.message)?;
  validate_image_ids(&request.image_ids)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubmitSessionInputRequest {
  pub session_key: String,
  pub request_id: String,
  pub text: String,
  #[serde(default)]
  pub image_ids: Vec<String>,
  #[serde(default)]
  pub model_selection: Option<crate::managed_sessions::MessageModelSelection>,
  #[serde(default)]
  pub delivery: Option<crate::DeliveryMode>,
  #[serde(default, skip_serializing_if = "HiddenTools::is_empty")]
  pub hidden_tools: HiddenTools,
}

/// Read a retained message receipt by exact identity without the original input.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInputReceiptLookup {
  pub session_key: String,
  pub request_id: String,
  pub fingerprint: [u8; 32],
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeliveryStatus {
  Accepted,
  NotSent,
  Unknown,
  Pending,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubmitSessionInputResponse {
  pub request_id: String,
  pub status: InputDeliveryStatus,
  pub message: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub model_result: Option<crate::managed_sessions::MessageModelResult>,
}

/// Preserve legacy text and attachment fingerprints.
/// Use the typed input fingerprint for receipt identity.
pub fn message_fingerprint(text: &str, image_ids: &[String]) -> [u8; 32] {
  if image_ids.is_empty() {
    return Sha256::digest(text.as_bytes()).into();
  }
  Sha256::digest(serde_json::to_vec(&(text, image_ids)).expect("string message fingerprint")).into()
}

/// Fingerprint a validated message payload for the input receipt ledger.
/// The ledger separately checks the exact request ID and session identity.
pub fn input_fingerprint(request: &SubmitSessionInputRequest) -> [u8; 32] {
  // Keep the v2 preimage byte-for-byte for durable receipts written before
  // tool visibility. The tagged v3 tuple binds the canonical nonempty set.
  let preimage = if request.hidden_tools.is_empty() {
    serde_json::to_vec(&(
      "session-input-v2",
      &request.text,
      &request.image_ids,
      &request.model_selection,
      request.delivery,
    ))
  } else {
    serde_json::to_vec(&(
      "session-input-v3",
      &request.text,
      &request.image_ids,
      &request.model_selection,
      request.delivery,
      request.hidden_tools.as_slice(),
    ))
  };
  Sha256::digest(preimage.expect("typed session input fingerprint")).into()
}

fn request_fingerprint(request: &SubmitSessionInputRequest, control: bool) -> [u8; 32] {
  receipt_fingerprint(&input_fingerprint(request), control)
}

fn receipt_fingerprint(fingerprint: &[u8; 32], control: bool) -> [u8; 32] {
  let namespace = if control {
    b"session-control:"
  } else {
    b"session-message:"
  };
  let mut hash = Sha256::new();
  hash.update(namespace);
  hash.update(fingerprint);
  hash.finalize().into()
}

/// Recompute the input identity stored by older Coordinator clients.
pub fn legacy_input_fingerprint(request: &SubmitSessionInputRequest) -> [u8; 32] {
  let legacy: [u8; 32] = match &request.model_selection {
    None => message_fingerprint(&request.text, &request.image_ids),
    Some(selection) => {
      Sha256::digest(serde_json::to_vec(&(&request.text, &request.image_ids, selection)).expect("message fingerprint"))
        .into()
    }
  };
  match request.delivery {
    None => legacy,
    Some(delivery) => {
      Sha256::digest(serde_json::to_vec(&("input-delivery-v1", legacy, delivery)).expect("delivery fingerprint")).into()
    }
  }
}

/// Compute the retained receipt fingerprint of an exact typed interaction answer.
pub fn interaction_answer_fingerprint(
  runtime_id: &str,
  instance_id: &str,
  interaction_id: &str,
  response: &InteractionResponse,
) -> [u8; 32] {
  let payload =
    serde_json::to_vec(&(runtime_id, instance_id, interaction_id, response)).expect("serializable interaction answer");
  let text = format!("session-control:interaction:{:x}", Sha256::digest(payload));
  receipt_fingerprint(&message_fingerprint(&text, &[]), true)
}

fn interaction_receipt_fingerprint(fingerprint: &[u8; 32]) -> [u8; 32] {
  let mut hash = Sha256::new();
  hash.update(b"session-interaction:");
  hash.update(fingerprint);
  hash.finalize().into()
}

const MAX_RECENT_REQUESTS: usize = 1024;

struct RequestState {
  receipts: ReceiptLedger<SubmitSessionInputResponse>,
  in_flight: HashSet<String>,
  pending_native_queues: HashSet<String>,
  pending_controls: HashMap<String, usize>,
  durable_commits: HashMap<String, ReceiptCommit>,
  uncertain_sessions: HashSet<String>,
  transitions: HashSet<String>,
}

impl Default for RequestState {
  fn default() -> Self {
    Self {
      receipts: ReceiptLedger::new(MAX_RECENT_REQUESTS),
      in_flight: HashSet::new(),
      pending_native_queues: HashSet::new(),
      pending_controls: HashMap::new(),
      durable_commits: HashMap::new(),
      uncertain_sessions: HashSet::new(),
      transitions: HashSet::new(),
    }
  }
}

#[derive(Clone, Default)]
pub struct InputBroker {
  state: Arc<Mutex<RequestState>>,
  journal: Option<MessageReceiptJournal>,
}

type ReceiptCommit = watch::Receiver<Option<SubmitSessionInputResponse>>;

enum ObservedReceipt {
  Ready(SubmitSessionInputResponse),
  Committing(ReceiptCommit),
}

impl ObservedReceipt {
  async fn wait(self, request_id: &str) -> SubmitSessionInputResponse {
    let receipt = match self {
      Self::Ready(response) => response,
      Self::Committing(mut commit) => commit
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|receipt| receipt.clone())
        .unwrap_or_else(|| journal_unavailable(request_id)),
    };
    for_request(receipt, request_id)
  }
}

impl RequestState {
  fn observe(
    &self,
    request_id: &str,
    target: &str,
    fingerprint: &[u8; 32],
  ) -> Result<Option<ObservedReceipt>, ReceiptError> {
    Ok(self.receipts.lookup(request_id, target, fingerprint)?.map(|receipt| {
      self
        .durable_commits
        .get(request_id)
        .map_or(ObservedReceipt::Ready(receipt), |commit| {
          ObservedReceipt::Committing(commit.clone())
        })
    }))
  }
}

struct NewReceipt {
  pending: SubmitSessionInputResponse,
  publish: Option<watch::Sender<Option<SubmitSessionInputResponse>>>,
}

#[derive(Clone, Copy)]
enum Submission {
  Message,
  BeginMessage,
  NativeQueue,
  BeginNativeQueue,
  Control,
  Interaction,
}

impl Submission {
  fn control(self) -> bool {
    matches!(self, Self::Control | Self::Interaction)
  }

  fn native_queue(self) -> bool {
    matches!(self, Self::NativeQueue | Self::BeginNativeQueue)
  }

  fn begin(self) -> bool {
    matches!(self, Self::BeginMessage | Self::BeginNativeQueue)
  }
}

/// Reserves the broker while a transport releases ownership and saves its new
/// route. Controls cannot enter after the switch has passed its idle check.
pub struct TransportTransition {
  broker: InputBroker,
  identity: String,
}

impl Drop for TransportTransition {
  fn drop(&mut self) {
    self
      .broker
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .transitions
      .remove(&self.identity);
  }
}

impl InputBroker {
  /// Keep exact message reservations across restarts of this daemon.
  pub fn with_message_receipt_journal(path: PathBuf) -> Self {
    Self {
      state: Arc::default(),
      journal: Some(MessageReceiptJournal::new(path)),
    }
  }

  pub fn begin_transition(&self, target: &str) -> Result<TransportTransition, String> {
    let identity = target.to_owned();
    let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.in_flight.contains(&identity)
      || state.pending_native_queues.contains(&identity)
      || state.pending_controls.contains_key(&identity)
      || state.uncertain_sessions.contains(&identity)
      || state.transitions.contains(&identity)
    {
      return Err(
        "A submission is pending or uncertain, or its transport is changing; reconcile it before switching".into(),
      );
    }
    state.transitions.insert(identity.clone());
    Ok(TransportTransition {
      broker: self.clone(),
      identity,
    })
  }

  pub fn has_unresolved(&self, target: &str) -> bool {
    let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
    state.in_flight.contains(target)
      || state.pending_native_queues.contains(target)
      || state.pending_controls.contains_key(target)
      || state.uncertain_sessions.contains(target)
  }

  pub fn receipt(&self, target: &str, request: &SubmitSessionInputRequest) -> Option<SubmitSessionInputResponse> {
    self.lookup_receipt(target, request, false)
  }

  /// Check an exact message before any target activation or attachment staging.
  /// A reused request UUID with a different target or input is a definite conflict.
  pub async fn message_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
  ) -> Result<Option<SubmitSessionInputResponse>, String> {
    match self
      .observe_message(target, &request.request_id, request_fingerprint(request, false))
      .await
    {
      Ok(receipt) => Ok(receipt),
      Err(JournalError::Conflict) => Ok(Some(receipt_conflict(&request.request_id))),
      Err(_) => Err("Could not verify the daemon's retained input receipt".into()),
    }
  }

  /// Inspect a retained message across daemon restarts without disclosing conflicts.
  pub async fn message_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Result<Option<SubmitSessionInputResponse>, String> {
    match self
      .observe_message(target, request_id, receipt_fingerprint(fingerprint, false))
      .await
    {
      Ok(receipt) => Ok(receipt),
      Err(JournalError::Conflict) => Ok(None),
      Err(_) => Err("Could not verify the daemon's retained input receipt".into()),
    }
  }

  async fn observe_message(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: [u8; 32],
  ) -> Result<Option<SubmitSessionInputResponse>, JournalError> {
    let live = self
      .observe_receipt(request_id, target, &fingerprint)
      .map_err(|_| JournalError::Conflict)?;
    if let Some(live) = live {
      return Ok(Some(live.wait(request_id).await));
    }
    let Some(journal) = self.journal.clone() else {
      return Ok(None);
    };
    let target = target.to_owned();
    let request_id = request_id.to_owned();
    tokio::task::spawn_blocking(move || journal.lookup(&request_id, &target, &fingerprint))
      .await
      .unwrap_or(Err(JournalError::Unavailable))
  }

  /// Read an exact retained message receipt without admitting a request or
  /// treating an ID/fingerprint conflict as a delivery result.
  pub fn retained_message_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_message_receipt_by_fingerprint(target, &request.request_id, &input_fingerprint(request))
  }

  /// Read a message receipt without the original message payload.
  pub fn retained_message_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(target, request_id, &receipt_fingerprint(fingerprint, false))
  }

  /// Read only the receipt for an exact admitted control.
  pub fn retained_control_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(target, &request.request_id, &request_fingerprint(request, true))
  }

  /// Inspect an exact native answer using its original fingerprint.
  pub fn retained_interaction_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(target, request_id, &interaction_receipt_fingerprint(fingerprint))
  }

  /// Inspect a control without admitting it or revealing receipt conflicts.
  pub fn retained_control_receipt_by_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.retained_receipt(target, request_id, &receipt_fingerprint(fingerprint, true))
  }

  pub fn interaction_receipt(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    self.lookup_fingerprint(target, request_id, &interaction_receipt_fingerprint(fingerprint))
  }

  fn retained_receipt(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    match self.observe_receipt(request_id, target, fingerprint) {
      Ok(Some(ObservedReceipt::Ready(receipt))) => Some(for_request(receipt, request_id)),
      _ => None,
    }
  }

  fn observe_receipt(
    &self,
    request_id: &str,
    target: &str,
    fingerprint: &[u8; 32],
  ) -> Result<Option<ObservedReceipt>, ReceiptError> {
    let key = self.receipt_key(request_id);
    self
      .state
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .observe(&key, target, fingerprint)
  }

  pub fn control_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
  ) -> Option<SubmitSessionInputResponse> {
    self.lookup_receipt(target, request, true)
  }

  fn lookup_receipt(
    &self,
    target: &str,
    request: &SubmitSessionInputRequest,
    control: bool,
  ) -> Option<SubmitSessionInputResponse> {
    self.lookup_fingerprint(target, &request.request_id, &request_fingerprint(request, control))
  }

  fn lookup_fingerprint(
    &self,
    target: &str,
    request_id: &str,
    fingerprint: &[u8; 32],
  ) -> Option<SubmitSessionInputResponse> {
    match self.observe_receipt(request_id, target, fingerprint) {
      Ok(Some(ObservedReceipt::Ready(receipt))) => Some(for_request(receipt, request_id)),
      Ok(_) => None,
      Err(_) => Some(receipt_conflict(request_id)),
    }
  }

  fn receipt_key(&self, request_id: &str) -> String {
    // The durable journal normalizes equivalent UUID spellings. Align the
    // daemon's memory ledger with it without rewriting the provider request.
    self
      .journal
      .as_ref()
      .and_then(|_| uuid::Uuid::parse_str(request_id).ok())
      .map_or_else(|| request_id.to_owned(), |id| id.to_string())
  }

  pub async fn submit_custom<F>(
    &self,
    target: &str,
    mut request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    request.session_key = target.to_owned();
    self.submit_with_mode(request, delivery, Submission::Message).await
  }

  /// Start the same detached delivery as `submit_custom` and return its
  /// broker receipt as soon as the request is reserved.
  pub async fn begin_custom<F>(
    &self,
    target: &str,
    mut request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    request.session_key = target.to_owned();
    self.submit_with_mode(request, delivery, Submission::BeginMessage).await
  }

  /// Dispatch an explicit queue input after the host has verified native
  /// queue support for this exact live binding.
  pub async fn submit_native_queue<F>(
    &self,
    target: &str,
    mut request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    request.session_key = target.to_owned();
    self.submit_with_mode(request, delivery, Submission::NativeQueue).await
  }

  /// Reserve the same native queue input and return the broker's pending receipt.
  pub async fn begin_native_queue<F>(
    &self,
    target: &str,
    mut request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    request.session_key = target.to_owned();
    self
      .submit_with_mode(request, delivery, Submission::BeginNativeQueue)
      .await
  }

  /// Answers and cancellation can unblock a message whose native admission is
  /// pending. They share receipts/uncertainty, but never wait on message admission.
  pub async fn submit_control<F>(
    &self,
    target: &str,
    mut request: SubmitSessionInputRequest,
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    request.session_key = target.to_owned();
    self.submit_with_mode(request, delivery, Submission::Control).await
  }

  /// Admit a native answer in its own receipt namespace using its verified digest.
  pub async fn submit_interaction<F>(
    &self,
    target: &str,
    request_id: String,
    fingerprint: [u8; 32],
    delivery: F,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    self
      .submit_prepared(
        target.to_owned(),
        request_id,
        delivery,
        Submission::Interaction,
        interaction_receipt_fingerprint(&fingerprint),
      )
      .await
  }

  pub async fn submit_with<F>(&self, request: SubmitSessionInputRequest, delivery: F) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    self.submit_with_mode(request, delivery, Submission::Message).await
  }

  async fn submit_with_mode<F>(
    &self,
    request: SubmitSessionInputRequest,
    delivery: F,
    submission: Submission,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let request_id = request.request_id.clone();
    if !request.hidden_tools.is_empty() && submission.control() {
      return receipt(
        &request_id,
        InputDeliveryStatus::NotSent,
        "Session controls cannot hide model tools",
      );
    }
    if let Err(error) = request.hidden_tools.validate_delivery(request.delivery) {
      return receipt(&request_id, InputDeliveryStatus::NotSent, &error.message);
    }
    if submission.native_queue() && request.delivery != Some(crate::DeliveryMode::Queue) {
      return receipt(
        &request_id,
        InputDeliveryStatus::NotSent,
        "Native queue admission requires explicit Queue delivery",
      );
    }
    let fingerprint = request_fingerprint(&request, submission.control());
    self
      .submit_prepared(request.session_key, request_id, delivery, submission, fingerprint)
      .await
  }

  async fn submit_prepared<F>(
    &self,
    target: String,
    request_id: String,
    delivery: F,
    submission: Submission,
    fingerprint: [u8; 32],
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let reservation = match self.reserve_local(&target, &request_id, fingerprint, submission) {
      Ok(reservation) => reservation,
      Err(previous) => return previous.wait(&request_id).await,
    };
    let begin_receipt = submission.begin().then(|| {
      reservation.publish.as_ref().map_or_else(
        || ObservedReceipt::Ready(reservation.pending.clone()),
        |publish| ObservedReceipt::Committing(publish.subscribe()),
      )
    });
    let broker = self.clone();
    // The committed reservation and delivery outlive the initiating request.
    let admitted_id = request_id.clone();
    let delivery = tokio::spawn(async move {
      broker
        .deliver_reserved(&target, &admitted_id, delivery, submission, fingerprint, reservation)
        .await
    });
    if let Some(observed) = begin_receipt {
      return observed.wait(&request_id).await;
    }
    delivery.await.unwrap_or_else(|_| {
      receipt(
        &request_id,
        InputDeliveryStatus::Unknown,
        "Delivery was interrupted. Check the conversation before sending again.",
      )
    })
  }

  fn reserve_local(
    &self,
    target: &str,
    id: &str,
    fingerprint: [u8; 32],
    submission: Submission,
  ) -> Result<NewReceipt, ObservedReceipt> {
    let key = self.receipt_key(id);
    let not_sent = |message| ObservedReceipt::Ready(receipt(id, InputDeliveryStatus::NotSent, message));
    let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
    match state.observe(&key, target, &fingerprint) {
      Ok(Some(previous)) => return Err(previous),
      Err(_) => return Err(ObservedReceipt::Ready(receipt_conflict(id))),
      Ok(None) => {}
    }
    if state.transitions.contains(target) {
      return Err(not_sent(
        "Session transport is changing; review its control route before sending",
      ));
    }
    if !submission.control()
      && (state.pending_native_queues.contains(target)
        || state.pending_controls.contains_key(target)
        || (!submission.native_queue() && state.in_flight.contains(target)))
    {
      return Err(not_sent("A message is already pending for this session."));
    }
    let pending = receipt(
      id,
      InputDeliveryStatus::Pending,
      "This message is still being sent. Check the conversation before sending again.",
    );
    match state
      .receipts
      .admit(key.clone(), target.to_owned(), fingerprint, pending.clone())
    {
      Ok(ReceiptAdmission::New) => {}
      Ok(ReceiptAdmission::Replay(previous)) => return Err(ObservedReceipt::Ready(previous)),
      Err(ReceiptError::Conflict) => return Err(ObservedReceipt::Ready(receipt_conflict(id))),
      Err(ReceiptError::Full) => return Err(not_sent("Too many messages are being sent. Try again shortly.")),
    }
    if submission.control() {
      *state.pending_controls.entry(target.to_owned()).or_default() += 1;
    } else if submission.native_queue() {
      state.pending_native_queues.insert(target.to_owned());
    } else {
      state.in_flight.insert(target.to_owned());
    }
    let publish = if self.journal.is_some() && !submission.control() {
      let (publish, commit) = watch::channel(None);
      // Keep the lane fenced while disk work runs without publishing the
      // in-memory Pending receipt until the durable reservation commits.
      state.durable_commits.insert(key, commit);
      Some(publish)
    } else {
      None
    };
    Ok(NewReceipt { pending, publish })
  }

  async fn deliver_reserved<F>(
    &self,
    target: &str,
    id: &str,
    delivery: F,
    submission: Submission,
    fingerprint: [u8; 32],
    reservation: NewReceipt,
  ) -> SubmitSessionInputResponse
  where
    F: Future<Output = Result<Admission, DeliveryError>> + Send + 'static,
  {
    let key = self.receipt_key(id);
    let journal = self.journal.as_ref().filter(|_| !submission.control());
    if let Some((journal, publish)) = journal.zip(reservation.publish) {
      let store = journal.clone();
      let request_id = id.to_owned();
      let scope = target.to_owned();
      let existing = tokio::task::spawn_blocking(move || store.reserve(&request_id, &scope, &fingerprint))
        .await
        .unwrap_or(Err(JournalError::Unavailable));
      let prior = match existing {
        Ok(ReceiptAdmission::New) => None,
        Ok(ReceiptAdmission::Replay(previous)) => Some(previous),
        Err(JournalError::Conflict) => Some(receipt_conflict(id)),
        Err(JournalError::Full) => Some(receipt(
          id,
          InputDeliveryStatus::NotSent,
          "The daemon input receipt journal is full.",
        )),
        Err(JournalError::Unavailable) => Some(journal_unavailable(id)),
      };
      if let Some(prior) = prior {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.release_lane(&key, target, submission);
        state.receipts.release_uncommitted(&key);
        publish.send_replace(Some(prior.clone()));
        return for_request(prior, id);
      }
      publish.send_replace(Some(reservation.pending));
      self
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .durable_commits
        .remove(&key);
    }

    let outcome = tokio::spawn(delivery).await.unwrap_or_else(|_| {
      Err(DeliveryError::uncertain(
        "Delivery was interrupted. The message may have been sent.",
      ))
    });
    let mut result = delivery_receipt(id, outcome);
    if let Some(journal) = journal {
      let store = journal.clone();
      let outcome = result.clone();
      let scope = target.to_owned();
      let saved =
        tokio::task::spawn_blocking(move || store.complete(&outcome.request_id, &scope, &fingerprint, &outcome)).await;
      if !matches!(saved, Ok(Ok(()))) {
        result = receipt(
          id,
          InputDeliveryStatus::Unknown,
          "Could not save the input receipt. The message may have been sent.",
        );
      }
    }
    self.finish_local(&key, target, submission, &result);
    result
  }

  fn finish_local(&self, key: &str, target: &str, submission: Submission, result: &SubmitSessionInputResponse) {
    let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
    state.release_lane(key, target, submission);
    if result.status == InputDeliveryStatus::Unknown {
      state.uncertain_sessions.insert(target.to_owned());
    }
    if result.status == InputDeliveryStatus::Unknown && (self.journal.is_none() || submission.control()) {
      state.receipts.retain_outcome(key, result.clone());
    } else {
      state.receipts.complete(key, result.clone());
    }
  }
}

impl RequestState {
  fn release_lane(&mut self, key: &str, target: &str, submission: Submission) {
    self.durable_commits.remove(key);
    if submission.control() {
      if let Some(count) = self.pending_controls.get_mut(target) {
        *count = count.saturating_sub(1);
        if *count == 0 {
          self.pending_controls.remove(target);
        }
      }
    } else if submission.native_queue() {
      self.pending_native_queues.remove(target);
    } else {
      self.in_flight.remove(target);
    }
  }
}

fn receipt(request_id: &str, status: InputDeliveryStatus, message: impl Into<String>) -> SubmitSessionInputResponse {
  SubmitSessionInputResponse {
    model_result: None,
    request_id: request_id.to_owned(),
    status,
    message: message.into(),
  }
}

fn for_request(mut receipt: SubmitSessionInputResponse, request_id: &str) -> SubmitSessionInputResponse {
  if receipt.request_id != request_id {
    receipt.request_id = request_id.to_owned();
  }
  receipt
}

fn receipt_conflict(request_id: &str) -> SubmitSessionInputResponse {
  receipt(
    request_id,
    InputDeliveryStatus::NotSent,
    "This request ID was already used for a different message.",
  )
}

fn journal_unavailable(request_id: &str) -> SubmitSessionInputResponse {
  receipt(
    request_id,
    InputDeliveryStatus::Unknown,
    "Could not verify the daemon's retained input receipt.",
  )
}

fn delivery_receipt(request_id: &str, outcome: Result<Admission, DeliveryError>) -> SubmitSessionInputResponse {
  let (outcome, model_result) = match outcome {
    Ok(Admission::WithModel { disposition, result }) => (
      Ok(match disposition {
        ModelInputDisposition::Accepted => Admission::Accepted,
        ModelInputDisposition::Started => Admission::Started,
        ModelInputDisposition::Queued => Admission::Queued,
        ModelInputDisposition::Steered => Admission::Steered,
      }),
      Some(result),
    ),
    Err(mut error) => {
      let result = error.model_result.take();
      (Err(error), result)
    }
    other => (other, None),
  };
  let (status, message) = match outcome {
    Ok(Admission::Accepted) => (InputDeliveryStatus::Accepted, "Agent accepted the input.".into()),
    Ok(Admission::Started) => (
      InputDeliveryStatus::Accepted,
      "Message accepted. Started a turn.".into(),
    ),
    Ok(Admission::QueuedFollowUp) => (
      InputDeliveryStatus::Accepted,
      "Message queued after the current turn.".into(),
    ),
    Ok(Admission::Queued) => (InputDeliveryStatus::Accepted, "Message queued by the agent.".into()),
    Ok(Admission::Steered) => (
      InputDeliveryStatus::Accepted,
      "Message accepted as steering for the active turn.".into(),
    ),
    Ok(Admission::WithModel { .. }) => unreachable!("model admission was unwrapped"),
    Err(error) => (
      if error.may_have_been_sent {
        InputDeliveryStatus::Unknown
      } else {
        InputDeliveryStatus::NotSent
      },
      error.message,
    ),
  };
  SubmitSessionInputResponse {
    model_result,
    request_id: request_id.to_owned(),
    status,
    message,
  }
}

#[cfg(test)]
mod tests;
