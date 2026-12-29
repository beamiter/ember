# Codex conversation view

The inline Codex reader opens for tool activity or a local file reference in a
recognized user or assistant message. A path in plain build output leaves
the full terminal visible. Recent messages appear above the original
composer. Consecutive tool actions start collapsed. Expand a group to
inspect its details.

Press **Page Up** to read the original scrollback. The first step keeps
context from the rows below the reader. Further presses move by a regular
page. **Page Down** returns to the live conversation, with a shorter step
near the bottom if needed. Choose **原始终端** to stay in the original
terminal at the live edge. Choose **收起活动** to restore the reader.

The projection reads at most 256 recent rows and 96 KiB within the active CLI scope. It does not change terminal history or send input. Eight bottom rows remain the real terminal. Approval prompts and alternate screens restore the complete original view. The viewport must have room for both conversation and composer.

File and image references use the existing read-only local preview panel after a click. The view uses the session's native working directory and does not open references automatically. Unsupported or unrecognized output remains visible as text.

After confirmation, Codex references can show the [native document preview](codex-native-preview.md).
Use **Previous** and **Next** for multi-page files, or select **Open in default app** to open the original file.
Remote previews and unconfirmed paths never offer the local opener.

The adapter tests cover a real decoded terminal history, the raw switch, the native composer reservation and an approval in the last visible rows. The shared projection tests cover the activity parser and link handling.

## Native Codex IDE

The conversation icon below Search in the left activity rail opens or closes the native Codex IDE workspace. Its tooltip identifies Codex IDE and its selected state follows the open panel. The rail stays available when the navigation sidebar is collapsed. Opening the workspace keeps the active session’s verified project directory. The user chooses a project directory and explicitly starts Codex. The launch screen describes workspace write access and on-request approval. A separate app-server client owns its thread list and conversation. This surface provides multiline input, send, interrupt, new/resume thread and one-request approval controls. Closing or disconnecting drops the client.

On opening, the project directory field accepts keyboard input. Click
**启动 Codex** or press Enter in that field to launch. Once Codex is ready,
the composer takes focus unless you have already selected another control.

Use **筛选历史** to find a loaded conversation by title or ID. Start with
`@review` for **[审查]** or `@draft` for **[草稿]**. Use `@work` for either
marker and `@both` for conversations with both. Add a space and a search
term to narrow the results, as in `@review search`. The filter ignores case
and surrounding whitespace. It reads only one complete prefix. Type
a second `@` to find literal text, as in `@@work`. Filtering keeps **新对话**
available and leaves the current conversation and draft in place. It never
searches draft or note text.

A new conversation uses its ID as a temporary title. Ember can use the first
confirmed user message as a title or show the title returned by a history
refresh. Text awaiting confirmation stays out of the searchable title, even
if the first send fails.

If the first page fails to load after a switch, click **重试加载当前对话**.
The button works even when the filter hides the active conversation. Retrying
keeps your draft and filter intact.

Choose the model and reasoning effort while the IDE is idle. The available
levels come from the local Codex server, including `max`, `ultra` and
`persistent` on models that offer them.

Select **只读**, **工作区写入** (default) or **完全访问** to set permissions
starting with the next message. The selection stays in effect for later
messages in this conversation until you change it.
Confirm full access only for trusted work. It allows commands, network
access and edits outside the project without individual prompts. Starting
or resuming another conversation clears full access. The selection does
not change the global configuration or override managed policies.

Press **Ctrl+V** in the composer to attach a screenshot to the current draft.
Review or remove it before sending. Pasted images are sent inline without
saving files in the project. The limit is eight attachments and 8 MiB of
pasted PNG, JPEG, WebP or GIF data per message. On Linux, image-only clipboard reads use `xclip` on X11 or `wl-paste` on Wayland.

Files and images are opened through the same local read-only preview panel after a click. This workspace owns keyboard input while open and does not send messages through the underlying terminal or the restricted Agent Task driver.

Open **提问目录** to see a numbered list of confirmed questions in the
loaded conversation. Pick a preview to jump directly to that question.
Clear any active search to show the directory and navigation buttons.
Use **上一问** and **下一问** to move between loaded questions. At the end
of the conversation, **上一问** selects the most recent question. Scrolling
up or selecting a question pauses automatic scrolling. New replies and
streaming updates light up **有新内容 ↓**. Click it or **回到最新** to
resume following the conversation. Loading earlier turns keeps your place.

**查找消息** (Ctrl+F) searches loaded messages, tool details and
file paths as literal text, ignoring case. Each matching message counts
once. After typing, choose **全部** (all), **提问** (confirmed prompts),
**回复** (replies and plans), **操作** (activities) or **变更** (file changes).
Choose **变更** to search recorded diffs and their paths while skipping
command output and ordinary mentions. Changing scope keeps
the current match when possible, otherwise it selects the first result.
Use **上一条** / **下一条** or Shift+Enter / Enter to move between matches.
Load earlier turns to include more history.

Enter `#3` to step through the third question, its replies and activities,
one match per nonempty message. Enter `#3 src/main.rs` to search only that
turn for a path. Use `#last` or `#last failed` to follow the most recent
confirmed question. You can combine either selector with a search scope.
The numbers follow the loaded questions and may change when older history
loads. Use `##3` or `##last` to search for the literal text.

Choose **定位原文** or press Alt+Enter in the search field to read the
selected message in context with automatic scrolling paused. This opens a
matched activity and leaves other activities as you had them. A pending
message cannot be located until it is confirmed. **清空** or Esc returns
to your previous reading position instead. Closing search resets the scope
to **全部**. **有新内容 ↓** returns to live output. Approvals stay visible.

**会话文件** lists up to 128 distinct project paths from loaded messages
and tool activity, most recent first. The list includes up to 24 structured
paths per file-change record and up to 16 references per other message.
Filter by relative path. The list uses loaded messages only. It never scans
the project or verifies the current contents of files on disk.

For files mentioned in several messages, **←** and **→** select an earlier
or later message. The count starts at 1 for the oldest loaded mention and
counts each message once. The selection follows new mentions until you use
an arrow. It then stays on that message across filtering and updates. If the
message leaves the loaded history, the selection returns to the latest mention.

**定位原文** jumps to the selected message. Choose **预览** and confirm to
read the file at that message's line and column when available. Project
previews reject symbolic links and paths outside the project. **插入路径**
appends only the relative path to the draft, without a line number or attachment.

### Trace a file change back to a question

In **会话文件**, choose **按提问**. Each numbered group lists the indexed
files Codex reported changing after that question, newest question first.
The numbers follow **提问目录** and can change when you load older history.
Questions without recorded changes and pending messages are omitted.

Search by question or project-relative path, ignoring case. A match anywhere
in a question shows all its files. A path match shows the matching files and
their count out of the group total. The timeline remembers its own filter.
Use **上一页** and **下一页** for more than 24 matches. A large group
can span pages. **看提问** opens the full question.

Enter `#3` to see only question 3. Enter `#3 src/` to filter that question
by path, even when the prompt mentions `src/`. Numbers follow the loaded
question list and may change when you load older history. Use `##3` to
search for the literal text `#3`.

When a filter hides some files, choose **审查匹配** to draft a read-only
review of the matching paths in that question across all pages.

Choose **整组审查** to append a read-only review request to your draft.
The button counts every indexed path in the question, including files hidden
by the filter or on other pages. The request includes the question number
and relative paths. The original prompt and diff stay in the transcript.
The editor keeps your text, images, picks and review marks. An identical
request or an addition exceeding 128 KiB leaves the draft unchanged.
You decide when to send it.

Choose **定位变更** to expand the last recorded change for that file within
the selected question, even if a later question changed it again. Use
**返回时间线** or **Esc** to return to the filtered list. Historical jumps preserve
reading marks, notes, selections and drafts. They read no files.

### Track unread changes

Choose **待审查** to see files with unread changes across all loaded
questions. **看变更** jumps to and expands the latest change for that
file, even if a later reply mentions it or you selected an earlier line.
Viewing a change leaves your read marks and draft selections intact.

Click **下一未阅** next to the read count to cycle through unread files
in index order, including paths outside your current filter. It expands
the latest change for each path. If a single change covers several files,
check the relative path above the conversation to see which one is active.

Use **标为已阅** or **撤销已阅** for the displayed file. **下一未阅** moves
on without marking anything and wraps to the first unread path. To mark
the current file and open the next unread change in one click, choose
**已阅并下一项**. This follows the full index, including filtered-out files.
For the last unread file, choose **标为已阅** to finish and stay on its
change. **退出审查** hides the controls.
The controls also close if the active change is revised or removed, or if
you search the conversation or jump to another message. Your file filters,
chosen mentions, selections, notes and draft stay in place.

Click **未阅** to mark that file as read. Use **已阅** to undo the mark.
The counter covers all changed files in the index, including those hidden
by your filters. Select **仅变更** to see both read and unread files.
You can select the remaining files to prepare a review
draft. A read mark neither approves an operation nor indicates success.

Marks stay in memory while you filter or reopen the file list. A new
change, a revision to the displayed change record, or its removal from
the index resets the mark.

### Follow up on file changes

Click **批注** next to a recorded change. Write a question or a suggestion
and click **保存批注**. Each conversation can hold one multiline note per
file, up to 32 files and 2,000 characters per note. Closing the file list
keeps your work in progress. Save before switching conversations. Unfinished
edits, file selections and the active review do not follow you.

While reviewing a file, click **批注** or **编辑批注** above the
conversation. Saving, cancelling or clearing a note returns focus to the
same review control if the change is still current. Your file filter,
selections, read marks and message draft stay in place. **继续批注**
reopens unfinished text, including after Esc. If the unfinished note is for
a different file, finish it in **会话文件** before starting another.
While composing with an input method, the editor shows the candidate
separately. Commit it before saving. Ctrl+Enter in the note editor never
sends a message. Holding Esc after dismissing the editor does not interrupt
the turn. Release Esc and press it again to interrupt.

Open **有批注** to see saved notes in the order you added them. Type part
of a path or note in **筛选批注或文件路径** to find it, including notes that
need confirmation. This filter is independent of the file path filter.
Choose **编辑批注** to revise or clear a note. If the change was revised,
replaced or removed, its note is marked **待核对** even if the file list was
closed at the time. Check the latest change and choose
**确认关联并保存** to use that note again. If the change left the file
index, you can still copy the text or clear the note.

**追加批注** adds every current note and its relative path to your draft,
including files outside the filter. The button shows the number included.
Notes awaiting confirmation are skipped and counted separately. You can
edit the result before sending. Appending preserves your earlier text,
attachments, selections, read marks and saved notes. If a change arrives
during the click or the draft would exceed 128 KiB, nothing is appended.

### Resume a review

Look for **[审查]** in the conversation list. In this window and project,
Ember remembers saved notes and read marks for up to eight other conversations
with review work. Returning to a conversation makes it the most recent.
When the list fills, the least recently used review is discarded.

Ember checks each file against the latest change on the first loaded page.
The change must be complete and its details and paths must match. Missing,
revised or truncated changes lose their read marks and their notes become
**待核对**. If you load an earlier page, confirm the note before using it
again.

Review work lives only in memory. Archiving a conversation clears its review.
Switching projects or quitting Ember clears all reviews. Closing the Codex
panel, disconnecting or reconnecting asks before discarding notes, including
those saved in other conversations. Choose **返回并保留批注** or press Esc
to keep working.

### Copy a review checklist

In **会话文件**, click **复制审查清单** next to the read count. This copies
a Markdown checklist to the system clipboard for a review or handoff. It
includes **every indexed change path**, even when a filter hides some files.
The list follows file order and shows progress and a checkbox for each path.

Current notes appear as literal code blocks under their files. The checklist
reports how many notes were skipped because they need confirmation, without
revealing those notes. It omits diffs, commands and conversation messages.
Check your notes for private information before sharing. Copying leaves the
draft, selections, read marks and saved notes intact. If the change list
updates during the click, check it again before retrying.

### Assemble a review across files

In **会话文件**, switch to **仅变更** to see paths with an explicit change
record. **本轮变更** narrows this to paths with a change record after the
last confirmed question in the loaded conversation. A pending question
does not start a new turn here. If no confirmed question is loaded, this
list stays empty until you load a question. Both filters apply to paths.
You can still navigate to earlier mentions and keep previous selections.

Choose a mention with the arrows, then click **选择** to keep its
exact location. **选中匹配** adds matches in list order until you have
32 distinct files. Filtering or closing the popup keeps your selection.
Open **仅已选** to check the complete list in selection order, including
paths hidden by the filter. Use **移除** and select again to change a
location, or **清空** to start over.

**插入已选** appends a list of relative paths with any recorded line and
column numbers. **审查草稿** also asks Codex for a read-only review of
correctness, regression risks and missing tests. This adds instructions to
the draft without changing the permission setting. Both actions preserve
existing text and attachments. Neither reads files nor sends the draft.

If a selected mention changes location or leaves the index, Ember removes
it. Choose **核对已选** to review what remains before inserting. An append
over 128 KiB leaves the draft and selection intact. A successful batch
append, changing projects or switching conversations clears the selection.

### Reuse conversation text

Choose **复用** on a question to reuse its text or **引用** on a reply to
append a Markdown quote. **引用代码** inserts only the selected code block
with a Markdown fence and leaves a blank line for your question. These
actions reuse a trailing blank line when you append more text. They keep
your existing draft and images, leave out the original message's attachments,
and place the cursor at the end for editing. Nothing is sent until you
send it. If the combined text
would exceed 128 KiB in UTF-8, the draft stays unchanged.

You can start writing the next message immediately after sending, even
while the conversation is being created, a reply is streaming, or approval
is pending. **引用** captures the reply so far. The new draft and its images
stay separate from the message in flight. Once the turn ends, press
**发送** or Ctrl+Enter to send the next message. Nothing is queued.

### Add an instruction during a turn

Click **补充本轮** to send your current text to the active turn. The button
becomes available once Codex confirms your original message and the turn
is running with no pending approval. Use plain text up to 64 KiB in UTF-8.
Remove attached images and clear the image path first. Ctrl+Enter never
sends this kind of instruction.

After the click, the composer keeps keyboard focus and your cursor position.
The text stays in the composer until Codex acknowledges this instruction.
Edits and new attachments are preserved while you wait. If the request is
rejected, interrupted or unconfirmed, check the conversation before retrying.
Ember never resends the instruction automatically.

### Preserve drafts across conversations

If a message appears under **发送未确认**, check the conversation before
retrying. **复制原文** copies the exact input text to the clipboard, leaving
out the warning and attachments. It is disabled for messages without text.
Copying keeps your current draft intact and never resends the message.

Unsent text, image paths and attachments stay in this window, keyed by the
project directory and thread. Each project has a separate new-thread draft.
Returning to a thread restores its draft, including after disconnecting.
The history menu marks other conversations with unsent or recoverable
messages as **[草稿]**, without displaying the draft text.
Resolve drafts and attachments before archiving a thread.
Ember checks that attached project files still belong to the project before sending.
Ember restores text and attachments if Codex rejects a submission or you
interrupt the creation of a new thread.
If you already started typing a follow-up, **切换暂存草稿** cycles through
recoverable drafts without sending them. If Codex reports that it is idle
before confirming a message, the original text and pasted images remain
available here. A later confirmation removes the untouched recovery copy.
Once you retrieve it, a late response cannot clear your edits. Check the
conversation before resending, especially after a disconnect.

The one-line **计划** / **思考摘要** control opens a scrollable view of
the plan and summary supplied by Codex. Click it again or press Esc to
close it. The conversation keeps its place.

Each approval starts at the top of **完整原文**, the frozen request in
JSON. Scroll through the command, working directory or file changes
before deciding. **查看摘要** switches to a shorter view that can be
truncated. Use **查看完整原文** to return. **仅允许这一次** and **拒绝**
apply to this request alone.
