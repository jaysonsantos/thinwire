---
name: schedule
description: >-
  Order scheduler for the Noodle loop. Reads .noodle/mise.json and writes
  .noodle/orders-next.json from the backlog, the active orders, and the recent
  history. Use when the loop asks for new orders or when /schedule is invoked.
schedule: "When orders are empty, after backlog changes, or when session history suggests re-evaluation"
---

# Schedule

Read `.noodle/mise.json`. Write `.noodle/orders-next.json`. The loop promotes that file to
`orders.json`: never write `orders.json` yourself. Do not edit code, and do not ask the user.

`noodle schema mise` and `noodle schema orders` are the only truth for the field names. The
examples in the `noodle` skill use some older names.

## Select the work

1. Take the items of `backlog` with the status `open`, in the order of the list. Each one is a GitHub
   issue that has the label `agent: ready`, and its `id` is the issue number. An item with the status
   `in_progress` is already claimed by this account: schedule it only for a retry (rule 3).
2. Skip an item that has an active order, or an order that waits for a merge review. Compare the item
   with `AGENTS.md`, the code, and `git log` first: skip an issue that is implemented already, and
   put its id in `action_needed`.
3. Read `recent_history` and `recent_events`. After one failure, schedule the item again and put
   the cause in `extra_prompt`. After two failures, do not schedule it: put its id in
   `action_needed`.
4. Skip an item that needs the user: a product decision, a secret, a live account, a test on a
   phone, or a change to `.github/workflows/` (see `AGENTS.md`). Put its id in `action_needed`.
5. After `merge_failed`, wait for the user. The usual cause is an uncommitted change in the main
   checkout, and a new agent cannot repair that.

Finish one item before you start the next one. Builds of this workspace are heavy, so do not make
parallel orders to go faster.

## Batch small items

The user prefers one larger commit to many small ones, because each full gate is slow. When some
small open items touch the same area, tell the agent of the first item to do them together. Name
each issue number in the prompt, so that the agent claims and closes each one.

## Make the order

- `id`: the backlog id (the issue number), as a string.
- `title`: the title of the item. `rationale`: the rule above that selected it.
- One `execute` stage for a clear item. Its `prompt` has the item title, the GitHub issue number,
  and what "done" means.
- An issue has a plan when `brain/plans/<number>-*/overview.md` exists. Then read the plan and make one `execute` stage for each open phase.
- For a large or unclear item with no plan, make one stage with no `do`. Its `prompt` asks for a
  plan in `brain/plans/<number>-<name>/` with the `plan` skill, with no implementation and no questions. Use an
  id such as `plan-<item id>`, not the item id.
- Read `task_types` for other task types, and obey the `schedule` text of each one.
- Stages of the same `group` run at the same time, and the default group is 0. Give sequential
  stages the groups 0, 1, 2, and so on.
- `with` and `model`: use `routing.defaults` of `.noodle.toml`. `runtime`: `process`.

```json
{
  "orders": [
    {
      "id": "<item id>",
      "title": "<item title>",
      "rationale": "first open issue with the label agent: ready",
      "stages": [
        {
          "do": "execute",
          "with": "<routing.defaults.provider>",
          "model": "<routing.defaults.model>",
          "runtime": "process",
          "group": 0,
          "prompt": "<what to change, the issue number, and what done means>"
        }
      ]
    }
  ]
}
```

With nothing to schedule, write `{"orders":[]}`. A missing file starts the scheduler again.
Check the JSON with `jq . .noodle/orders-next.json` before you end.
