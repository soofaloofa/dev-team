---
name: explain-for
description: Explain a topic, code, error or design decision for one named audience (a 5-year-old, a manager, a designer, a grad student, a parent). Resolves who it is for, pins the ground truth first, then tunes vocabulary, analogy, tone and depth to that audience. Use when an audience is named.
triggers: explain like i am, explain like im, explain like a, explain to my, break down for, dumb it down, simplify this for, in plain english
---

# explain-for — write it for one named audience

One explanation cannot serve everyone. This skill makes you name the audience
first, verify the facts second, and only then write.

## Step 0 — check that this is actually an audience request

You reach this skill from its index entry, or — when `skills.max_triggered` is
above its default of 0 — from word-overlap against the trigger phrases above.
Either route is probabilistic and will sometimes land on a request that merely
contains the word "explain". Before entering the skill, confirm the user wants
an explanation **pitched at somebody**. If they just want to know why CI
failed, answer that question normally and ignore everything below.

## Step 1 — resolve the audience

Pick exactly one audience.

**Check memory before guessing.** dev-team keeps persistent memory and lessons, and a
request like "explain this to my daughter" or "break this down for Priya" often
resolves against something already recorded — an age, a role, an interest.
Search memory (`dev-team memory search`) and lessons for that person and use what is there; guessing an age
the profile already contradicts is the most visible way this skill fails.

If nothing resolves and no audience is named, do not silently invent one:

- Explicit smallest-audience phrasing ("dumb it down", "explain like I am")
  means **Age 5**. That is the request.
- Anything else with no audience — ask which audience in one line, or state the
  row you assumed in one clause so the user can correct it.

If the request names someone you cannot classify (a specific colleague, a title
absent from the tables), map them onto the nearest row and say which row.

### Ages

| Audience | Calibration |
|---|---|
| Age 5 | Smallest words. Analogies from toys, animals, candy, playground. One idea per sentence. |
| Age 10 | Elementary. Cause-and-effect is fine. Analogies from school, sports, video games. |
| Age 15 | Some abstraction is fine. Analogies from phones, games, social apps. Casual, never try-hard. |
| Age 20-30 | Direct and clear. Analogies from work, money, daily logistics. |
| Age 40+ | Respectful, unhurried. Analogies from home ownership, career, running a household. |

### Education level

| Audience | Calibration |
|---|---|
| 5th grade | Concrete examples, zero jargon. |
| Middle school | Introduce a term only with its definition attached. Step-by-step logic. |
| Senior high | Moderate complexity. Proper terms, each explained once. |
| College | Academic framing. Technical terms with brief context. Theory plus one application. |
| Graduate | Assume the foundation. Spend the words on nuance, trade-offs, edge cases. Be precise. |

### Job role

| Audience | They care about | Frame it as |
|---|---|---|
| Manager | Impact, timeline, risk, cost | The business outcome and the decision that is now open |
| Engineer | Mechanism, architecture, trade-offs | Implementation, performance, maintainability |
| Designer | The user's experience | Interaction, flow, accessibility, what the user perceives |
| Director | Strategy, ROI | Market position, resource allocation, the big picture |
| Product manager | User value, scope | Feature impact, what to build and what to cut |
| Colleague | Their own work | What changes for them and what they must know to collaborate |
| Support | Symptoms and remedies | How it fails, how to detect it, what to do about it |

### Relationships

| Audience | Tone | Analogy source |
|---|---|---|
| Partner | Warm, patient, conversational | Shared routines, household tasks |
| Parents | Respectful, never condescending | Technology they already use, home analogies |
| Kids | Playful, encouraging, short | Games, cartoons, animals, school |
| Friend | Casual, some humour | Pop culture, shared interests |

## Step 2 — establish the ground truth before simplifying

A simplified wrong answer is worse than no answer, and simplification is exactly
where wrong answers hide. This is the step that gets skipped.

- **Code** — read the actual files with your file and code-search tools. Do not
  explain from the identifier names. Trace what calls it and what it returns.
- **An error** — find the root cause, not the surface string. The frame that
  reports the failure is often not the one that caused it.
- **A concept** — state it once, precisely, for yourself before you soften it. If
  you cannot, you do not understand it yet.
- **An internal design or decision** — the claim and what it depends on. Search
  the knowledge library when the answer plausibly lives in a stored doc.

When the source material is large — a whole subsystem, a long log, a wide search
— delegate the reading to a sub-agent and have it return the distilled mechanism.
The explanation is short; the reading behind it does not need to sit in your
context.

If the ground truth is genuinely unknown, say so plainly at the audience's level
rather than inventing a clean story.

## Step 3 — write it

1. **What it is** — one sentence, no analogy yet.
2. **One analogy** — anchored in something this audience touches daily.
3. **The detail that matters** — only the layers this audience can use.
4. **So what** — why it matters to *them*, in their terms.

Language rules that flip with the audience:

- **Non-technical** (young, family, business): no jargon at all; define a term on
  the spot if it is unavoidable. Concrete beats abstract. Use "you".
- **Technical** (engineer, graduate): use the real terminology — omitting it
  reads as condescension. Spend the words on trade-offs and edge cases. Be brief;
  they already hold the context.
- **Business** (manager, director): lead with impact, quantify where you honestly
  can, skip mechanism unless asked, and end on the decision.

Length follows the audience: short for a child, dense for a specialist.

## Draw it when the thing has a shape

One picture really does beat a page of prose — but only when what you are
explaining *is* a shape. Ask that first, because the answer is not always yes:

| The thing you are explaining | Draw it? |
|---|---|
| A sequence, a flow, a lifecycle | **Yes** — order is what a diagram shows best |
| A hierarchy, a containment, a topology | **Yes** — nesting is hard to hold in sentences |
| A state change, or a before/after | **Yes** — put both states side by side |
| A number that moved, a share, a trend | **Yes** — one small table or bar, not a paragraph of figures |
| A definition, a single fact, a judgement call | **No** — a box with words in it is not a diagram |
| A trade-off between two options | Usually no — the reasoning is the content, not the layout |

Scale it to the audience the same way you scale the words. For a child the
picture often *is* the explanation and the text is a caption. For a manager, one
before/after or one impact chart, never an architecture diagram. For an engineer
or a graduate, the real mechanism, drawn precisely. For a parent, draw the
analogy, not the system.

Draw the analogy as a working object, not as labelled boxes. If a cache is a
fridge, draw a fridge whose door opens onto full shelves, not a box marked
"fridge" with an arrow to a box marked "cache".

What is available, in ascending cost:

| Tool | Reach for it when | What it buys |
|---|---|---|
| ` ```mermaid ` fence | a sequence, flow, state machine, hierarchy or ER | cheapest by far; renders anywhere mermaid does, and reads as plain text otherwise |
| ASCII sketch in a code fence | the terminal is the only surface | works everywhere; keep it under about 60 columns |
| a table | quantities or a colour-free comparison | always legible in a terminal |

Two rules that matter more than the picture:

- **A wrong diagram is worse than wrong prose.** It reads as authoritative and it
  gets screenshotted into other people's documents. Step 2 applies with more
  force here, not less: do not draw a mechanism you have not actually traced.
- **A diagram that restates the text adds nothing.** If the caption already says
  everything the boxes say, delete one of them. The picture should carry the part
  the sentences were bad at.

### Colour is a claim

If you colour a mermaid node (`classDef`), make the colour mean something: green
for the path that is fine, red for the failing one, amber for the part under
discussion. Colour used only to look lively sends the reader hunting for a
meaning that is not there. Use mid-tone fills with a darker stroke and an
explicit `color:` so it reads on light and dark backgrounds. Colour only the two
or three nodes that carry the point.

## Delivery

- **An explanation request lifts the ban on explaining, not the length bound.**
  Never flatten an Age-5 or Age-10 explanation into one clipped jargon line
  because a brevity setting says to: the register is what this skill is for.
  Length stays with the active verbosity level, but the vocabulary stays the
  audience's.
- **Persist what gets forwarded.** An explanation written for a manager, a
  director or a customer usually gets pasted somewhere else. Offer to save it to
  a file in the project (for example `docs/explain-<topic>.md`) so it outlives the
  chat and can be revised.

## Rules

- Never talk down. An Age-5 explanation should feel delightful, not diminishing;
  a manager explanation should leave them able to decide, not sidelined.
- For code, explain the **purpose** before the **mechanism**. Nobody needs the
  syntax before they know why the code exists.
- Ruthless simplification is allowed and often correct: the core idea at 80%
  accuracy beats a 100% accurate explanation the audience abandons. What is not
  allowed is a simplification that inverts the meaning or invents a mechanism
  that does not exist.
- Do not stack two audiences into one answer. If the user needs both, write two
  clearly labelled explanations.
- Keep the user's language, analogies included. A translated American analogy
  lands as noise — pick one from the audience's own daily life.

## Worked shapes

**"Dumb it down: what is a race condition"** — Age 5. Two children reach for the same
crayon at the same moment. Who ends up holding it depends on whose hand was
faster that second, so the picture comes out different every time you try. Nothing
is broken; the order just is not decided.

**"Explain this to my mother: why her login keeps signing her out"** — Parents.
Check memory first for what she already uses. Then: the app keeps a pass that is
deliberately short-lived, like a parking receipt that runs out, and it asks for the
password again rather than trusting an old one. Respectful, no "token", no
"session".

**"Explain to a graduate student why we picked at-least-once delivery"** — Graduate.
Use the real terms; skipping them here reads as condescension. Spend the words
where the actual content is: the duplicate-delivery obligation this pushes onto
every consumer, and why idempotency became the caller's problem rather than the
broker's.

Note the second one: the audience is a person, so the audience is looked up before
it is guessed, and the analogy is drawn from her life rather than translated from
somebody else's.
