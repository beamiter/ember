# Codex conversation view

When a live Codex command owns a native inline session, the pane presents recent user and assistant messages above the original terminal composer. Consecutive structured tool activity starts collapsed. Each group can be expanded. The visible “原始终端” control restores the original terminal history and “收起活动” returns to the conversation view.

The projection reads at most 256 recent rows and 96 KiB within the active CLI scope. It does not change terminal history or send input. Eight bottom rows remain the real terminal. Approval prompts and alternate screens restore the complete original view. The viewport must have room for both conversation and composer.

File and image references use the existing read-only local preview panel after a click. The view uses the session's native working directory and does not open references automatically. Unsupported or unrecognized output remains visible as text.

The adapter tests cover a real decoded terminal history, the raw switch, the native composer reservation and an approval in the last visible rows. The shared projection tests cover the activity parser and link handling.

## Native Codex IDE

The sidebar's “Codex IDE” button opens a dedicated local-project workspace. The user chooses a project directory and explicitly starts Codex. The launch screen describes workspace write access and on-request approval. A separate app-server client owns its thread list and conversation. This surface provides multiline input, send, interrupt, new/resume thread and one-request approval controls. Closing or disconnecting drops the client.

Files and images are opened through the same local read-only preview panel after a click. This workspace owns keyboard input while open and does not send messages through the underlying terminal or the restricted Agent Task driver.
