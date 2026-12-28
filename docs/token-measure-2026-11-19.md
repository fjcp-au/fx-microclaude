# Tokens the repo agents re-read per turn: long conversations against fresh ones

Measured 2026-11-19, from the session logs of 17 Nov 00:00 to 19 Nov 17:52 (local time). Backlog item 20261106225447 (on-demand task agents), step 1.


## The answer

- **Not worth it as a general rule.** Starting each self-contained request in a fresh conversation saves about 20% of the weighted cost of all agents at best, and that best case assumes the fresh conversation needs no re-orientation at all (it reads nothing the history held).

- **The break-even is about 14k tokens of re-orientation per turn.** That is one or two file reads or a short summary. Above it, fresh conversations cost more than the long ones:

  | re-orientation tokens per fresh turn | weighted cost of the mail turns, fresh against actual | saving on all agents' total |
  | -----------------------------------: | ----------------------------------------------------: | --------------------------: |
  |                                    0 |                                                   76% |                         20% |
  |                                  10k |                                                   93% |                          6% |
  |                                  25k |                                                  117% |                        -14% |

- **Why the saving is small:** the repo agents' turns are long (about 40 API calls), so each turn's own work grows its context from the first call's size to about the same size either way. A fresh start removes only the history carried in at the first call (about 12k to 25k tokens for most agents), and the 0.1× price of a cache read makes that cheap. It adds a cache write of the prefix when no sibling ran in the last hour (73 of 333 mail turns), and the re-orientation.

- **Which agents:** the saving is concentrated where the carried history is large against the turn's work:

  | agent                                          | weighted cost, fresh against actual (r=0 / 10k / 25k) | why                                                        |
  | ---------------------------------------------- | ----------------------------------------------------: | ---------------------------------------------------------- |
  | coordinator (arch)                             |                                      53% / 85% / 134% | short turns (about 10 calls) on a 50k context              |
  | scok                                           |                                       60% / 75% / 99% | 50k first-call context, 25 calls a turn                    |
  | navi                                           |                                       43% / 62% / 91% | 49k first-call context, 5 calls a turn (4 mail turns only) |
  | macs, isos, miha, mitb, mitp, maha, misk, mics |                78% to 86% / 91% to 99% / 111% to 120% | long turns (25 to 50 calls) on a 21k to 36k context        |

  Only coordinator, scok and navi pass 10k of re-orientation with a clear saving, and coordinator turns the sign by 25k. The agents that spend the most tokens (macs, isos, miha, mitb) are the ones with the least to gain.

- **Warm cache already does most of the work.** The median gap between turns is 0 to 14 minutes for the busy agents (coordinator, macs, isos, miha, maha, scok, navi). Mitb, mitp, misk and mics have median gaps of 95 to 153 minutes, so over half their turns open on a cold cache, whichever way they start.

- **Compaction since miha 2.5.0 is working as designed:** the harness compacts at about 118k and lands at 3k to 10k (a summary), mid-turn in most cases, so contexts no longer climb toward the old limit. The first-call context median fell from 49k before to 42k after (small sample).

- **Better levers than a fresh conversation per request**, from what the numbers show:
  - Shrink the prefix and the carried history that every call re-reads. The prefix is 9k to 13k tokens and is a third of the median first-call context for most agents.
  - Compact at a lower threshold than 150k for the agents with long turns (their calls average 57k to 63k of prompt anyway).
  - Use a fresh conversation (or a task agent) only for work that needs almost no history: the saving is real only below about 10k of re-orientation, and for agents with large carried contexts and short turns (coordinator, scok, navi).


## What was measured, and what was not

- **Logs:** `~/.local/state/fx-agents/<repo>-<conversation>-<agent>.yaml`, the main conversation of each agent, read-only. The extraction scanner is `docs/token-measure-2026-11-19/extract.py`; the analysis is `docs/token-measure-2026-11-19/analyse.py` (both run with `uv run`).

- **Not reachable:** Claude's own transcripts in `~/.claude/projects/` are outside the sandbox, and they hold per-call usage. So per-call figures are not available for the claude core. The session logs hold only one usage total per turn (`claude-result`), from 17 Nov on. Everything per call below is derived (see the estimator).

- **Agents:** the agents with six or more turns in the window are "repo agents" in the tables (this includes the coordinator, arch, which runs on Opus; weights are relative to the same model's input price, so its absolute cost is higher). The other sessions (one-off sessions of other repos, one to four turns each) are left out of the tables: together they re-read about 33M prompt tokens, against about 520M for the mail turns of the repo agents.

- **A turn** is one `claude-result` event: the work done between the human input (or mail) and the result. API calls per turn is `num_turns`. The logs split an assistant message into one event per content block, so counting `claude-message` events overstates the calls; the tool-call batches plus one match `num_turns`.

- **Mail turns** are turns whose triggering input had `origin: mail` or began "check your macromail". They are 333 of the turns and 81% of the prompt tokens, so they dominate the measure.


## Method

- **First-call context (estimator).** For a turn with `n` calls, total prompt `T` (read + write + uncached) and new tokens `N` (write + uncached): if the cache was warm at the turn's start, only the new tokens are written, so the first call's context is `T/n - N/2`; if `N` exceeds the mean prompt per call the turn began cold, and the first call's context is `2T/n - N`. Prompts are assumed to grow linearly within a turn. It is floored at the prefix.

- **Validation:** on the micro-core stretches of the same logs, where per-call prompt sizes are logged, 42 turns of three or more calls: the median error is 0% and the p90 error 3%. These are different conversations and a different core, so the claude-core accuracy is not proven, but the linear-growth assumption is the same; it is weakest on turns with a mid-turn compaction (the context drops partway).

- **Prefix:** the system prompt's character count (`claude-session`) at 3.6 characters a token, plus 800 for Claude Code's own prompt. The scaffold turns of fresh conversations are 10k to 12k per call, which agrees (the tool list is `alwaysLoad`, so it is in the prefix). The compaction logs' "tokens after" of 3k to 10k does not include the prefix.

- **Counterfactual:** for each mail turn, the same work (calls, output, and the growth within the turn) begun from the prefix plus the request text, with `r` extra tokens of re-orientation (re-reading what the history held) spread over the calls after the first. A fresh conversation writes the prefix and request to the cache if the same agent made no call in the hour before.

- **Weights:** cost relative to an uncached input token: cache read 0.1×, 1-hour cache write 2×, input 1×, output 5×. The logs do not say which cache lifetime Claude Code used; a 5-minute write (1.25×) would make fresh conversations a little cheaper than shown.

- **Bias:** the counterfactual is optimistic for fresh conversations, since it keeps the same number of calls and does not charge for the errors a fresh agent might make without history. The `r` columns are how that is priced in.


## Per turn

- Prompt per call includes cache reads, writes and uncached input. Uncached input is a few tens of tokens per turn and is negligible.

| agent       |             model | turns | calls | calls/turn | first-call ctx (median) | avg prompt/call | read/turn | write/turn | uncached/turn | out/turn | prefix |
| ----------- | ----------------: | ----: | ----: | ---------: | ----------------------: | --------------: | --------: | ---------: | ------------: | -------: | -----: |
| coordinator |   claude-opus-5-5 |   340 |  3563 |         10 |                     53k |             60k |      600k |        10k |            18 |       3k |    13k |
| macs        | claude-sonnet-5-5 |    47 |  2305 |         49 |                     39k |             62k |    2,719k |        75k |            74 |      18k |    12k |
| isos        | claude-sonnet-5-5 |    33 |  1351 |         41 |                     44k |             63k |    2,281k |        67k |            61 |      14k |    12k |
| miha        | claude-sonnet-5-5 |    27 |  1112 |         41 |                     29k |             59k |    2,353k |        63k |            66 |      12k |     9k |
| mitb        | claude-sonnet-5-5 |    18 |   769 |         43 |                     31k |             57k |    2,287k |        75k |            67 |      16k |     9k |
| mitp        | claude-sonnet-5-5 |    15 |   523 |         35 |                     33k |             57k |    1,846k |        73k |            53 |      16k |     9k |
| maha        | claude-sonnet-5-5 |    20 |   520 |         26 |                     25k |             45k |    1,386k |        51k |            41 |      10k |     9k |
| scok        | claude-sonnet-5-5 |    17 |   417 |         25 |                     50k |             62k |    1,392k |        42k |            38 |      10k |     9k |
| misk        | claude-sonnet-5-5 |    10 |   370 |         37 |                     27k |             57k |    2,080k |        69k |            58 |      14k |     9k |
| mics        | claude-sonnet-5-5 |     7 |   195 |         28 |                     23k |             49k |    1,387k |        51k |            44 |       9k |    10k |
| navi        | claude-sonnet-5-5 |     8 |    42 |          5 |                     71k |             63k |      273k |        21k |            10 |       1k |     9k |


## Before and after miha 2.5.0

Split at 2026-11-19 13:27+11:00, over the repo agents.

| phase             | turns | calls | calls/turn | first-call ctx (median) | (max) | avg prompt/call | read/turn | write/turn | cold |
| ----------------- | ----: | ----: | ---------: | ----------------------: | ----: | --------------: | --------: | ---------: | ---: |
| before miha 2.5.0 |   499 |  9446 |         19 |                     49k |  113k |             58k |    1,063k |        26k |  21% |
| after miha 2.5.0  |    43 |  1721 |         40 |                     42k |  102k |             56k |    2,157k |        67k |  51% |

- The two periods are not like for like: the "after" window is a busy four hours of the heaviest agents (macs, isos), so turns are longer and bigger, and a mid-turn compaction makes the estimator call the turn "cold" (it pays a write of the whole new context). Do not read the 51% as a fall in cache warmth.
- What the change did do is cap the context: the largest first-call context fell from 113k to 102k and every compaction of the "after" period landed at 3k to 10k.


## Cache warmth

"Cold first calls" are turns the estimator judges to have begun with a cache write of the whole prompt, and so include turns that began right after a compaction.

| agent       | turns | median gap | p90 gap | gaps > 1 h | cold first calls | of turns | tokens rewritten by them |
| ----------- | ----: | ---------: | ------: | ---------: | ---------------: | -------: | -----------------------: |
| coordinator |   340 |      1 min |  10 min |         4% |               17 |       5% |                    0.76M |
| macs        |    47 |      1 min | 161 min |        15% |               20 |      43% |                    0.44M |
| isos        |    33 |      0 min | 290 min |        24% |               15 |      45% |                    0.41M |
| miha        |    27 |      4 min | 298 min |        41% |               16 |      59% |                    0.42M |
| maha        |    20 |     14 min | 365 min |        30% |               14 |      70% |                    0.36M |
| mitb        |    18 |     95 min | 430 min |        56% |               13 |      72% |                    0.34M |
| scok        |    17 |     10 min | 625 min |        41% |                7 |      41% |                    0.29M |
| mitp        |    15 |    153 min | 504 min |        60% |               11 |      73% |                    0.29M |
| misk        |    10 |    148 min | 705 min |        60% |                6 |      60% |                    0.21M |
| navi        |     8 |      9 min | 298 min |        38% |                2 |      25% |                    0.12M |
| mics        |     7 |     99 min | 393 min |        57% |                4 |      57% |                    0.07M |

- A cold start rewrites the whole context, so a fresh conversation costs the same extra write for its (smaller) prefix whenever the gap exceeds the hour. The right-hand column is small next to the reads: the cache misses cost about 0.3M to 0.8M tokens per agent, against 20M to 130M tokens read.


## Prefix against history

| agent       | prefix (estimated) | median first-call context, mail turns | history in it | prefix share |
| ----------- | -----------------: | ------------------------------------: | ------------: | -----------: |
| coordinator |                13k |                                   50k |           37k |          27% |
| isos        |                12k |                                   36k |           25k |          32% |
| macs        |                12k |                                   35k |           24k |          33% |
| maha        |                 9k |                                   21k |           12k |          44% |
| mics        |                10k |                                   23k |           13k |          42% |
| miha        |                 9k |                                   28k |           19k |          33% |
| misk        |                 9k |                                   27k |           19k |          32% |
| mitb        |                 9k |                                   31k |           21k |          30% |
| mitp        |                 9k |                                   33k |           23k |          29% |
| navi        |                 9k |                                   49k |           40k |          19% |
| scok        |                 9k |                                   50k |           41k |          18% |

- The prefix is a fixed cost every call re-reads in either design; only the "history in it" column is what a fresh conversation removes.
- Within a turn the prompt keeps growing (tool results, thinking), so the average prompt per call (45k to 63k) is well above the first call's context.


## Counterfactual: mail turns, fresh against actual

`r` is the re-orientation tokens per fresh turn. "Weighted" is the weighted cost defined above.

| agent       | mail turns | calls | first-call ctx | actual prompt | fresh prompt (r=0) | fresh/actual | r=10k | r=25k | weighted r=0 | weighted r=10k | weighted r=25k |
| ----------- | ---------: | ----: | -------------: | ------------: | -----------------: | -----------: | ----: | ----: | -----------: | -------------: | -------------: |
| macs        |         44 |  2283 |            35k |       130.10M |            103.22M |          79% |   97% |  122% |          86% |            99% |           118% |
| coordinator |        149 |  1639 |            50k |        92.39M |             31.35M |          34% |   50% |   74% |          53% |            85% |           134% |
| isos        |         26 |  1283 |            36k |        73.70M |             54.07M |          73% |   90% |  116% |          81% |            94% |           114% |
| miha        |         25 |  1105 |            28k |        64.71M |             47.94M |          74% |   91% |  116% |          80% |            94% |           114% |
| mitb        |         18 |   769 |            31k |        42.52M |             31.25M |          73% |   91% |  118% |          81% |            94% |           114% |
| mitp        |         15 |   523 |            33k |        28.79M |             19.40M |          67% |   85% |  112% |          78% |            91% |           111% |
| maha        |         18 |   495 |            21k |        27.80M |             20.02M |          72% |   89% |  115% |          79% |            93% |           115% |
| scok        |         17 |   417 |            50k |        24.39M |              9.99M |          41% |   57% |   82% |          60% |            75% |            99% |
| misk        |         10 |   370 |            27k |        21.49M |             15.17M |          71% |   87% |  112% |          78% |            91% |           111% |
| mics        |          7 |   195 |            23k |        10.06M |              6.75M |          67% |   86% |  114% |          80% |            96% |           120% |
| navi        |          4 |    38 |            49k |         2.07M |              0.57M |          27% |   44% |   68% |          43% |            62% |            91% |
| **all**     |        333 |  9117 |                |       518.01M |            339.72M |          66% |   83% |  108% |          76% |            93% |           117% |

| mail turns, all agents |  actual | fresh r=0 | fresh r=10k | fresh r=25k |
| ---------------------- | ------: | --------: | ----------: | ----------: |
| cache reads            | 504.19M |   328.13M |     412.64M |     539.46M |
| cache writes           |  13.81M |    11.58M |      14.91M |      19.91M |
| output                 |   3.06M |     3.06M |       3.06M |       3.06M |

| all agents                                        |      value |
| ------------------------------------------------- | ---------: |
| mail turns' share of all prompt tokens            |        81% |
| mail turns' share of all weighted cost            |        83% |
| mail turns that began on a cold cache (estimated) | 109 of 333 |
| fresh conversations whose prefix would be cold    |  73 of 333 |
| weighted saving at r=0, of all agents' total      |        20% |
| weighted saving at r=10k, of all agents' total    |         6% |
| weighted saving at r=25k, of all agents' total    |       -14% |

- Raw prompt tokens fall by a third at r=0, but those tokens are mostly cache reads at a tenth of the price, which is why the weighted saving is smaller (24% on the mail turns).
- Output is 3M tokens either way, but at 5× it is a sixth of the actual weighted cost, which also dilutes the saving.
- The coordinator is 149 of the 333 mail turns but only 18% of the actual prompt tokens: it runs short turns on a big context, which is the case where fresh starts pay. It is also an Opus agent, so a token saved there is worth more than one saved on a Sonnet agent; the weights here do not show that.


## Compactions

Counts before / after miha 2.5.0. Claude-core compactions are the `claude-compacted` events (Claude Code's own compaction; before 2.5.0 they carry only the summary's size, not the context's); harness compactions are the `compacted` events, with the context size before and after, which exist only from 2.5.0. Idle compactions are the `idle-compact` events.

| agent (before / after miha 2.5.0) | claude-core compactions | harness compactions | micro-core compactions | idle compactions |
| --------------------------------- | ----------------------: | ------------------: | ---------------------: | ---------------: |
| macs                              |                 20 / 16 |               0 / 8 |                  0 / 0 |            2 / 0 |
| isos                              |                  6 / 16 |              0 / 16 |                  0 / 0 |            2 / 0 |
| coordinator                       |                  19 / 8 |               0 / 0 |                  0 / 0 |            6 / 0 |
| miha                              |                   6 / 7 |               0 / 1 |                  0 / 0 |            5 / 0 |
| mitb                              |                   9 / 3 |               0 / 3 |                  0 / 0 |            4 / 0 |
| maha                              |                   5 / 4 |               0 / 4 |                  0 / 0 |            2 / 1 |
| mitp                              |                   5 / 2 |               0 / 0 |                  0 / 0 |            3 / 1 |
| misk                              |                   2 / 3 |               0 / 3 |                  0 / 0 |            2 / 1 |
| scok                              |                   2 / 3 |               0 / 0 |                  0 / 0 |            1 / 2 |
| milo                              |                   1 / 1 |               0 / 1 |                  0 / 0 |            1 / 1 |
| mics                              |                   3 / 0 |               0 / 0 |                  0 / 0 |            2 / 0 |
| microproxy                        |                   1 / 1 |               0 / 1 |                  0 / 0 |            1 / 0 |
| fix-spaces                        |                   0 / 1 |               0 / 1 |                  0 / 0 |            0 / 1 |
| dictate                           |                   0 / 1 |               0 / 1 |                  0 / 0 |            0 / 1 |
| micl                              |                   0 / 1 |               0 / 1 |                  0 / 0 |            0 / 1 |
| logos                             |                   1 / 0 |               0 / 0 |                  0 / 0 |            1 / 0 |
| mama                              |                   1 / 0 |               0 / 0 |                  0 / 0 |            1 / 0 |
| nanomcp                           |                   1 / 0 |               0 / 0 |                  0 / 0 |            1 / 0 |
| **all**                           |                 82 / 67 |              0 / 40 |                  0 / 0 |           34 / 9 |

| harness compactions | count | median before | min before | max before | median after | max after |
| ------------------- | ----: | ------------: | ---------: | ---------: | -----------: | --------: |
| mid-turn            |    34 |          118k |       117k |       124k |           6k |       10k |
| between turns       |     6 |          101k |        92k |       114k |           3k |        4k |

- The claude-core and harness columns overlap: after 2.5.0 each harness compaction is usually logged together with a claude-core event for the same compaction (same timestamp), so the "after" columns are not additive. Before 2.5.0 the sizes of Claude Code's compactions are not in the logs.
- The harness compacts at about 118k, below the 150k threshold, because the reserve for the compaction request itself is taken off it.
- A mid-turn compaction costs one cache write of the prefix plus the summary (about 15k to 20k), then calls resume on a small context: it is already most of what a fresh conversation would give mid-task, without losing the request.


## Caveats

- The per-call sizes of the claude core are estimates (see the estimator); a transcript-based check would need `~/.claude/projects/`, which is outside the sandbox.
- The window is three days and one pattern of work (a busy afternoon of 19 Nov dominates "after"); the "after" figures are small samples.
- The counterfactual assumes the same number of calls and the same output; real fresh turns would differ in either direction, which the `r` columns stand in for.
- Prices are ratios, not dollars, and do not distinguish Opus from Sonnet.
- The one-off sessions are not in the counterfactual; their turns are few and not mail-driven.
