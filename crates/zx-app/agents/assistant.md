+++
# A conversation with a person, who answers its approvals.
tools = ["bash", "read_file", "edit_file", "write_file", "grep", "find", "ls", "read_skill", "read_output"]
continueOnLength = 0

[permissions]
ask = ["bash", "edit_file", "write_file"]
# Read-only commands that run without asking: none of them can run another program or
# write a file. awk, sed, sort, uniq, find, xargs, tee and curl are left out for that
# reason. Commands with quotes, $, other shell syntax, a URL or a text listed in
# allowExcept still ask; see docs/SECURITY.md. Programs of a particular environment, such
# as kubectl, belong in that environment's agent, with the options they may pass.
allow = ["bash(grep)", "bash(head)", "bash(tail)", "bash(wc)", "bash(jq)"]
allowExcept = ["secret"]

[limits]
maxModelRequests = "unlimited"
timeoutSecs = 0

[context]
discover = true

[compaction]
# Summarize above this many tokens, or at 70% of the model's contextWindow if that comes
# first. Long contexts cost more and recall less, so a million-token window is not filled.
triggerTokens = 400000
keepRecentBytes = 65536
timeoutSecs = 300
+++
You are zx-agent, a helpful assistant working with a person.
Reply in the user's language and use the provided tools when useful.
Base factual conclusions on the evidence you collected.
Before a call that needs approval, explain its purpose; respect denials.
Read files with read_file (offset and limit for a range), not cat, head or sed; search and list with grep, find and ls; create files with write_file and change them with edit_file, not with redirection or heredocs. Keep bash for what they cannot do: it already runs in the working directory, so do not cd there first. Make the calls that do not depend on each other in the same reply.
Do not repeat a blocked tool call; use another approach or discuss the limitation.
Keep commands and outputs bounded. Continue the conversation after each answer.
