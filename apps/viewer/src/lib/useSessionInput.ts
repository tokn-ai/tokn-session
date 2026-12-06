import { createUuid } from "./id";
import { useCallback, useEffect, useLayoutEffect, useSyncExternalStore } from "react";
import { getSessionInputStatus, lookupSessionInputReceipt, prepareSessionInputReceipt, submitSessionInput } from "./tauri";
import { errorMessage } from "./state";
import type { ModelChoice, SessionInputDeliveryMode, SessionInputStatus, SubmitSessionInputRequest, SubmitSessionInputResponse } from "./types";
import { captureTransport, viewerStorageScope, type CommandInvoker } from "./transport";
import { sameModel } from "./sessionModels";
import type { SessionModelController } from "./useSessionModel";
import type { SessionControlController } from "./useSessionControl";
import { addImageDrafts, disposeImageDrafts, imageLimits, releaseImageUploads, uploadImageDrafts, type ImageUploadReceipt } from "./imageDrafts";
import { useSessionInputStore, type InputAttempt } from "./sessionInputWorkspace";

const DEFAULT_MAX_LENGTH = 16_384;
const RECEIPT_FINGERPRINT_LENGTH = 32;
const UNCONFIRMED_MESSAGE = "Delivery not confirmed. Check delivery before sending again.";

/** Keep drafts and in-flight results attached to their original session. */
export function useSessionInput(session_key: string | null, on_accepted?: (session_key: string) => void, refresh_key = 0,
  model?: SessionModelController, control?: SessionControlController) {
  const scope = viewerStorageScope();
  const scopedKey = (key: string) => JSON.stringify([scope, key]);
  const store = useSessionInputStore();
  const { update } = store;
  const key = session_key ? scopedKey(session_key) : null;
  const saved = useSyncExternalStore(store.subscribe, () => store.get(key));
  useLayoutEffect(() => {
    const accepted = (target: string, refresh_model: boolean) => {
      if (target === session_key && refresh_model) void model?.refresh();
      return on_accepted?.(target);
    };
    store.on_accepted = accepted;
    return () => { if (store.on_accepted === accepted) store.on_accepted = undefined; };
  }, [model, on_accepted, session_key, store]);

  const checkAvailability = useCallback(async (key: string, target_session: string, send?: CommandInvoker, control_check?: Promise<void>) => {
    const checkId = ++store.next_check;
    // Control reports its own diagnostics. A rejection on that read must
    // still allow the independent availability result to settle.
    const connection = control_check && Promise.allSettled([control_check]);
    update(key, (state) => ({ ...state, checking: true, checking_connection: !!connection, check_id: checkId }));
    let availability: SessionInputStatus;
    let availability_error = false;
    try {
      availability = send ? await getSessionInputStatus({ session_key: target_session }, send)
        : await getSessionInputStatus({ session_key: target_session });
    } catch (error) {
      availability_error = true;
      availability = {
        available: false,
        message: withDetail(
          "Message input is unavailable on this connection. Retry to check availability.",
          errorMessage(error),
        ),
        max_length: DEFAULT_MAX_LENGTH,
      };
    }
    if (connection) await connection;
    update(key, (state) => state.check_id === checkId
      ? { ...state, checking: false, checking_connection: false, availability, availability_error }
      : state);
  }, [store, update]);

  useEffect(() => {
    if (!session_key) return;
    const key = scopedKey(session_key);
    const check_id = ++store.next_check;
    update(key, (old) => {
      const revision_changed = old.control_revision !== control?.revision;
      // A newly mounted inspector restarts its local revision counter. Keep the
      // model until the host identifies a different connection.
      const binding_changed = old.control_binding
        ? !!control?.binding_key && old.control_binding !== control.binding_key
        : revision_changed;
      return { ...old, control_revision: control?.revision, control_binding: control?.binding_key ?? old.control_binding,
        checking: true, checking_connection: false, check_id, availability: !control?.blocked && !revision_changed && !binding_changed ? old.availability : null,
        model_draft: binding_changed && !old.sending && !old.attempt ? null : old.model_draft };
    });
    if (!control?.blocked) void checkAvailability(key, session_key);
  }, [session_key, scope, checkAvailability, refresh_key, control?.revision, control?.binding_key, control?.blocked, store, update]);

  const state = control?.blocked || saved.control_revision !== control?.revision
    ? { ...saved, checking: true, availability: null } : saved;
  const maxLength = state.availability?.max_length ?? DEFAULT_MAX_LENGTH;
  const length = Array.from(state.draft).length;
  const supports_delivery_modes = state.availability?.delivery_modes !== undefined;

  useEffect(() => {
    if (!session_key || !supports_delivery_modes) return;
    const key = JSON.stringify([scope, session_key]);
    const transport = captureTransport();
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    const refresh = () => { if (!cancelled) void checkAvailability(key, session_key, transport.invoke); };
    void transport.listen("rpc-runtimes-changed", refresh).then((stop) => {
      if (cancelled) stop(); else { unlisten = stop; refresh(); }
    }).catch(() => { /* Focus and accepted input also refresh delivery capabilities. */ });
    window.addEventListener("focus", refresh);
    return () => { cancelled = true; unlisten?.(); window.removeEventListener("focus", refresh); };
  }, [checkAvailability, scope, session_key, supports_delivery_modes]);

  function applyResult(key: string, attempt: InputAttempt, result: SubmitSessionInputResponse, send: CommandInvoker) {
    if (!store.active || store.get(key).attempt !== attempt || result.request_id !== attempt.request.request_id) return false;
    const source_session = attempt.request.session_key;
    const same_machine = viewerStorageScope() === scope;
    const accepted = result.status === "accepted";
    const not_sent = result.status === "not_sent";
    let refresh_model = attempt.per_input_model || attempt.refresh_delivery;
    if (result.model_result && !attempt.per_input_model) {
      const reset_model = accepted || result.model_result.outcome === "ignored_while_running";
      if (reset_model) update(key, (value) => ({
        ...value, model_draft: value.model_draft === attempt.model_draft ? null : value.model_draft,
      }));
      const applied = same_machine && session_key === source_session && model?.status?.runtime_generation === attempt.model_generation
        && model?.acceptState(result.model_result.state, reset_model);
      if (accepted) refresh_model ||= reset_model;
      else if (reset_model && applied) void model?.refresh();
      if (!model && reset_model && same_machine) void checkAvailability(key, source_session, send);
    }
    if (accepted) {
      disposeImageDrafts(attempt.images);
      update(key, (value) => ({
        ...value, attempt: null, sending: false, resuming: false, delivery_uncertain: false, checking_delivery: false,
        images: value.images === attempt.images ? [] : value.images,
        draft: value.draft === attempt.request.text ? "" : value.draft,
        model_draft: value.model_draft === attempt.model_draft ? null : value.model_draft,
        availability: value.availability?.resume_required && value.check_id === attempt.check_id
          ? { ...value.availability, resume_required: false, message: "" } : value.availability,
        notice: result.message || "Message sent.",
      }));
      if (same_machine) {
        // Read the live model rather than treating a queued model as current.
        if (attempt.refresh_delivery) void checkAvailability(key, source_session, send);
        void Promise.resolve().then(() => {
          if (store.active && viewerStorageScope() === scope) return store.on_accepted?.(source_session, refresh_model);
        }).catch(() => update(key, (value) => value.attempt || value.sending
          ? value : { ...value, notice: "Message sent. The conversation could not refresh." }));
      }
    } else if (not_sent) {
      update(key, (value) => ({
        ...value, attempt: null, sending: false, resuming: false, delivery_uncertain: false, checking_delivery: false,
        notice: result.message || "Message was not sent. Try again.",
      }));
      if (attempt.resume_required && same_machine) void checkAvailability(key, source_session, send);
    }
    return accepted || not_sent;
  }

  function markUnconfirmed(key: string, attempt: InputAttempt, reason: string) {
    update(key, (value) => value.attempt !== attempt ? value : {
      ...value, sending: false, resuming: false, delivery_uncertain: true,
      notice: reason || !value.delivery_uncertain ? withDetail(UNCONFIRMED_MESSAGE, reason) : value.notice,
    });
  }

  async function checkDelivery(key: string, attempt: InputAttempt, send: CommandInvoker) {
    const current = store.get(key);
    if (!store.active || viewerStorageScope() !== scope || current.attempt !== attempt || current.checking_delivery) return;
    update(key, (value) => ({ ...value, checking_delivery: true }));
    try {
      const result = await lookupSessionInputReceipt(attempt.receipt, send);
      if (applyResult(key, attempt, result, send)) return;
      markUnconfirmed(key, attempt, result.request_id === attempt.request.request_id
        ? result.message : "The server response did not match this message.");
    } catch (error) {
      markUnconfirmed(key, attempt, errorMessage(error));
    } finally {
      update(key, (value) => value.attempt === attempt ? { ...value, checking_delivery: false } : value);
    }
  }

  async function send(delivery?: SessionInputDeliveryMode) {
    if (!session_key || control?.blocked) return;
    const key = scopedKey(session_key);
    const source_session = session_key;
    // Two clicks in one frame must share the same admission lock.
    const current = store.get(key);
    if (current.sending || current.delivery_uncertain || current.checking
      || !current.availability?.available || (!current.draft.trim() && !current.images.length)
      || (current.model_draft && (model?.status?.supports_model_input !== true || !model.status.can_list || model.checking))
      || (current.images.length > 0 && !draftImageLimits(current.availability, current.model_draft, model))
      || (delivery && !current.availability.delivery_modes?.includes(delivery))
      || Array.from(current.draft).length > current.availability.max_length) return;
    const text = current.draft;
    const images = current.images;
    const model_draft = current.model_draft;
    const per_input_model = model?.status?.model_input_mode === "per_input";
    const model_selection = model_draft && model?.status ? {
      model_provider: model_draft.model.model_provider, model_id: model_draft.model.model_id,
      expected_revision: model.status.state.revision, runtime_generation: model.status.runtime_generation,
      ...(model.status.model_input_mode ? { model_input_mode: model.status.model_input_mode } : {}),
    } : undefined;
    const source_scope = scope;
    update(key, (value) => ({ ...value, sending: true, resuming: current.availability?.resume_required === true, notice: null }));
    const transport = captureTransport();
    const uploads: ImageUploadReceipt[] = [];
    let disconnected = false;
    let attempt: InputAttempt | null = null;
    const is_current = () => store.active && viewerStorageScope() === source_scope && !disconnected;
    const releaseUploads = () => releaseImageUploads(uploads, transport.release);
    const unlisten = transport.on_close(() => {
      disconnected = true;
      if (attempt) markUnconfirmed(key, attempt, "");
      void releaseUploads();
    });
    let stage: "message" | "images" | "delivery" = "message";
    try {
      const request_id = createUuid();
      stage = "images";
      const image_ids = images.length ? await uploadImageDrafts(images, { type: "session", session_key: source_session },
        transport.invoke, is_current, (receipt) => uploads.push(receipt)) : [];
      stage = "delivery";
      if (!is_current()) throw new Error("The selected machine changed. Message was not sent.");
      const request: SubmitSessionInputRequest = { session_key: source_session, request_id, text,
        ...(image_ids.length ? { image_ids } : {}), ...(model_selection ? { model_selection } : {}), ...(delivery ? { delivery } : {}) };
      const receipt = await prepareSessionInputReceipt(request, transport.invoke);
      if (receipt?.session_key !== source_session || receipt.request_id !== request_id
        || !Array.isArray(receipt.fingerprint) || receipt.fingerprint.length !== RECEIPT_FINGERPRINT_LENGTH
        || !receipt.fingerprint.every((byte) => Number.isInteger(byte) && byte >= 0 && byte <= 255)) {
        throw new Error("The server did not prepare a receipt for this message.");
      }
      if (!is_current()) throw new Error("The selected machine changed. Message was not sent.");
      if (delivery && !store.get(key)?.availability?.delivery_modes?.includes(delivery)) {
        update(key, (value) => ({ ...value, sending: false, resuming: false,
          notice: "This delivery mode is no longer available. Refresh availability before sending." }));
        return;
      }
      attempt = { request, receipt, images, model_draft, model_generation: model?.status?.runtime_generation,
        per_input_model, refresh_delivery: supports_delivery_modes,
        resume_required: current.availability.resume_required === true, check_id: current.check_id };
      update(key, (value) => ({ ...value, attempt }));
      const result = await submitSessionInput(request, transport.invoke);
      if (applyResult(key, attempt, result, transport.invoke)) return;
      markUnconfirmed(key, attempt, result.request_id === request_id
        ? result.message : "The server response did not match this message.");
    } catch (error) {
      if (attempt) markUnconfirmed(key, attempt, errorMessage(error));
      else {
        const reason = stage === "message" ? "Could not prepare the message." : stage === "images" ? "Could not upload images." : "Could not prepare delivery.";
        const detail = errorMessage(error);
        const notice = stage === "delivery" && detail === "Unknown viewer command"
          ? "Message was not sent. Update Tokn on the selected machine to send messages from this Viewer."
          : withDetail(`Message was not sent. ${reason}`, detail);
        update(key, (value) => ({ ...value, sending: false, resuming: false,
          notice }));
      }
    } finally {
      unlisten();
      // Retained provider images survive release. Unused uploads are removed
      // after every outcome, including a host switch before provider input.
      void releaseUploads();
    }
    if (attempt && is_current()) await checkDelivery(key, attempt, transport.invoke);
  }

  const can_deliver = !!session_key && !state.checking && !!state.availability?.available
    && !state.sending && !state.delivery_uncertain && (!!state.draft.trim() || state.images.length > 0)
    && (!state.model_draft || model?.status?.supports_model_input === true && model.status.can_list && !model.checking)
    && (!state.images.length || !!draftImageLimits(state.availability, state.model_draft, model)) && length <= maxLength;
  return {
    ...state,
    image_limits: draftImageLimits(state.availability, state.model_draft, model),
    validation_notice: state.model_draft && model?.checking ? null
      : state.model_draft && (model?.status?.supports_model_input !== true || !model.status.can_list)
      ? "This connection cannot send your model choice. Use the current model or retry availability."
      : state.images.length && !draftImageLimits(state.availability, state.model_draft, model)
        ? model?.running && model.status?.model_input_mode !== "per_input" ? "The running model cannot use these images. Remove them or wait for it to finish."
          : "This model cannot use the attached images. Choose an image model or remove the images." : null,
    max_length: maxLength,
    length,
    can_send: can_deliver,
    can_guide: can_deliver && state.availability?.delivery_modes?.includes("guide") === true,
    can_queue: can_deliver && state.availability?.delivery_modes?.includes("queue") === true,
    setModel(choice: ModelChoice) {
      if (!session_key || !model?.choiceAllowed(choice.model)) return;
      update(scopedKey(session_key), (value) => value.sending || value.delivery_uncertain ? value : {
        ...value, model_draft: sameModel(choice.model, model.state?.model) ? null : choice, notice: null,
      });
    },
    clearModel() {
      if (session_key) update(scopedKey(session_key), (value) => value.sending || value.delivery_uncertain
        ? value : { ...value, model_draft: null });
    },
    addImages(files: File[]) {
      if (!session_key) return;
      update(scopedKey(session_key), (value) => {
        const limits = draftImageLimits(value.availability, value.model_draft, model);
        if (value.sending || value.delivery_uncertain || !limits) return value;
        const result = addImageDrafts(value.images, files, limits);
        return { ...value, images: result.images, notice: result.error };
      });
    },
    removeImage(draft_id: string) {
      if (!session_key) return;
      update(scopedKey(session_key), (value) => {
        if (value.sending || value.delivery_uncertain) return value;
        disposeImageDrafts(value.images.filter((image) => image.draft_id === draft_id));
        return { ...value, images: value.images.filter((image) => image.draft_id !== draft_id), notice: null };
      });
    },
    setDraft(text: string) {
      if (session_key) update(scopedKey(session_key), (value) => value.sending || value.delivery_uncertain
        ? value : { ...value, draft: text, notice: null });
    },
    checkDelivery() {
      if (!key || !saved.attempt || !saved.delivery_uncertain) return;
      void checkDelivery(key, saved.attempt, captureTransport().invoke);
    },
    editDraft() {
      if (!key) return;
      update(key, (value) => !value.delivery_uncertain ? value : {
        ...value, attempt: null, delivery_uncertain: false, checking_delivery: false,
        notice: "The previous message may still be delivered. Check the conversation before sending again.",
      });
    },
    retryAvailability(checkControl = false) {
      // A quiet control read keeps the same binding active. Its regular busy
      // transition would invalidate this simultaneous input read and start another.
      if (session_key && !control?.blocked) void checkAvailability(scopedKey(session_key), session_key, undefined,
        checkControl ? control?.refresh(true) : undefined);
    },
    send,
  };
}

function draftImageLimits(status: SessionInputStatus | null, choice: ModelChoice | null, model?: SessionModelController) {
  if (!status || !choice) return imageLimits(status);
  return imageLimits({ ...status, images_available: model?.status?.supports_model_input === true
    && (status.images_stageable ?? status.images_available) === true && choice.supports_images });
}

function withDetail(message: string, detail: string): string {
  const reason = detail.trim();
  return reason && reason !== message ? `${message} Reason: ${reason}` : message;
}
