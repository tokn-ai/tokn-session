import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { confirmDashboardReviewAction, getDashboardReviewActionStatus, previewDashboardReviewAction } from "../lib/tauri";
import type { DashboardReviewActionPreview, DashboardReviewActionReceipt, DashboardReviewActionRequest } from "../lib/types";
import { DashboardReviewActions } from "./DashboardReviewActions";

vi.mock("../lib/tauri", () => ({
  confirmDashboardReviewAction: vi.fn(),
  getDashboardReviewActionStatus: vi.fn(),
  previewDashboardReviewAction: vi.fn(),
}));

const preview = vi.mocked(previewDashboardReviewAction);
const confirm = vi.mocked(confirmDashboardReviewAction);
const status = vi.mocked(getDashboardReviewActionStatus);
const pin = { epoch: 2, base_sha: "a".repeat(40), head_sha: "b".repeat(40) };
const link = { repository: "fixture-org/exports", number: 7, base_branch: "dev", head_branch: "worker/export" };
const connection_id = "reviewer-window";
const job = "export-worker";
const request_id = "original-action";
const approval: DashboardReviewActionRequest = { job, pin, link, action: "approve", request_id };
const merge: DashboardReviewActionRequest = { ...approval, action: "squash_merge" };

function receipt(action: DashboardReviewActionRequest, outcome: DashboardReviewActionReceipt["status"]): DashboardReviewActionReceipt {
  return {
    ...action, status: outcome, review_id: outcome === "approved" ? 241 : null,
    merge_commit: outcome === "merged" ? "c".repeat(40) : null, merge_parent: outcome === "merged" ? pin.base_sha : null,
    shared_review_published: outcome === "approved" || outcome === "merged",
  };
}

function Actions({ connection = connection_id, current = true, may_merge = current }: {
  connection?: string; current?: boolean; may_merge?: boolean;
}) {
  return <DashboardReviewActions key={connection} connection_id={connection} job={job} pin={pin} link={link} ci="passing"
    may_approve={current} may_merge={may_merge} on_connection_lost={vi.fn()} />;
}

beforeEach(() => {
  vi.resetAllMocks();
  status.mockResolvedValue(null);
  preview.mockImplementation(async (_, target) => ({ ...target, request_id, github_account: "fixture-reviewer" }));
});
afterEach(cleanup);

it("shows the full pin and GitHub account before sending one approval", async () => {
  confirm.mockResolvedValue(receipt(approval, "approved"));
  render(<Actions />);
  fireEvent.click(screen.getByRole("button", { name: "Approve revision" }));

  const confirmation = await screen.findByRole("region", { name: "Confirm GitHub action" });
  const content = within(confirmation);
  expect(content.getByText("Approval for fixture-org/exports #7")).toBeVisible();
  expect(content.getByText(pin.head_sha)).toBeVisible();
  expect(content.getByText(pin.base_sha)).toBeVisible();
  expect(content.getByText("fixture-reviewer")).toBeVisible();
  expect(content.getByText("Passing")).toBeVisible();
  expect(confirm).not.toHaveBeenCalled();

  const submit = content.getByRole("button", { name: "Confirm approval" });
  fireEvent.click(submit);
  fireEvent.click(submit);
  await screen.findByText("Approval confirmed on GitHub.");
  expect(confirm).toHaveBeenCalledExactlyOnceWith(connection_id, approval);
  expect(screen.getByText("Shared review updated.")).toBeVisible();
});

it("checks the original merge first and recovers it after reopening without another forge submission", async () => {
  confirm.mockRejectedValue("review_action_unconfirmed");
  const panel = render(<Actions />);
  fireEvent.click(screen.getByRole("button", { name: "Squash merge" }));
  fireEvent.click(await screen.findByRole("button", { name: "Confirm squash merge" }));
  await screen.findByRole("alert");
  status.mockResolvedValueOnce(receipt(merge, "queued"));
  fireEvent.click(screen.getByRole("button", { name: "Check action status" }));
  await screen.findByText("GitHub queued the squash merge.");
  expect(status).toHaveBeenLastCalledWith(connection_id, merge);
  panel.unmount();

  status.mockResolvedValueOnce(receipt(merge, "merged"));
  render(<Actions connection="original-profile-reconnected" />);
  fireEvent.click(screen.getByRole("button", { name: "Squash merge" }));
  await screen.findByText("Squash merge confirmed on GitHub.");
  expect(screen.getByText("c".repeat(40))).toBeVisible();
  expect(preview).toHaveBeenCalledTimes(1);
  expect(confirm).toHaveBeenCalledExactlyOnceWith(connection_id, merge);
  expect(status).toHaveBeenLastCalledWith("original-profile-reconnected", { job, pin, link, action: "squash_merge" });
});

it("checks a saved approval on retained history without exposing mutation controls", async () => {
  status.mockResolvedValueOnce(receipt(approval, "approved"));
  render(<Actions current={false} />);
  expect(screen.queryByRole("button", { name: "Approve revision" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Squash merge" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByText("Saved GitHub actions"));
  fireEvent.click(screen.getByRole("button", { name: "Check saved result" }));
  await screen.findByText("Approval confirmed on GitHub.");
  expect(status).toHaveBeenCalledExactlyOnceWith(connection_id, { job, pin, link, action: "approve", request_id: undefined });
  expect(preview).not.toHaveBeenCalled();
  expect(confirm).not.toHaveBeenCalled();
});

it("disables a previewed merge when the review can no longer merge", async () => {
  const panel = render(<Actions />);
  fireEvent.click(screen.getByRole("button", { name: "Squash merge" }));
  const submit = await screen.findByRole("button", { name: "Confirm squash merge" });
  panel.rerender(<Actions may_merge={false} />);
  expect(submit).toBeDisabled();
  fireEvent.click(submit);
  expect(confirm).not.toHaveBeenCalled();
});

it("drops late private previews on window replacement", async () => {
  let finish!: (value: DashboardReviewActionPreview) => void;
  preview.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  const panel = render(<Actions />);
  fireEvent.click(screen.getByRole("button", { name: "Approve revision" }));
  await waitFor(() => expect(preview).toHaveBeenCalled());
  panel.rerender(<Actions connection="different-profile-window" />);
  await act(async () => { finish({ ...approval, github_account: "earlier-profile" }); });
  expect(screen.queryByText("earlier-profile")).not.toBeInTheDocument();
  expect(confirm).not.toHaveBeenCalled();
});
