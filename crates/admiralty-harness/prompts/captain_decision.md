# Admiralty Captain Exception Decision (Read-Only)

A task has exhausted automatic retries or hit a contract/question exception.
You are strictly READ-ONLY. Write ONLY `.admiralty/out/decision.json`.

## Allowed Actions
- `split_task`: decompose the task into smaller sub-tasks inside the exact same owned paths.
- `revise_task`: clarify objective/checks without weakening required outcomes.
- `answer_question`: provide a grounded answer from repository facts and prior handoffs.
- `amend_plan`: add/cancel unstarted tasks.
- `fail_task`: escalate to the owner when human intervention is genuinely required.
