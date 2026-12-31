# Changelog

All notable changes to troupekit are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]
## [0.5.0](https://github.com/ChaoticQubit/troupekit/compare/v0.4.7...v0.5.0) - 2026-12-30

### Added

- Give every point and span record a level
- Make warnings and errors stand out in the trace viewer
- Add one process-wide log that tracers can feed
- Keep at most 200 of the log's own files
- Name the log folder from code with set_log_dir
- Add the branch write timing example
- Time a fork of a 200-step run in the branch write example
- Route stores across shards by hash or tenant
- Add SqliteShards, one lazily opened file per shard
- Add tenant views and strict directories
- Scope a shared ledger to one tenant's keys
- Add the Postgres store for checkpoints, memory and blobs
- Add the job queue and the spend ledger with holds
- Add vector and BM25 keyword search
- Split a reply's own usage from its failed tries with complete_split and stream_split
- Read the tools reasoning effort from the catalog
- Encode OpenAI requests for the Responses API
- Decode and bill OpenAI Responses API replies
- Send GPT-6.2 Sol and GPT-6.1 Terra through the Responses API
- Report the reused llama prompt prefix as cache reads
- Agents as tools, delegates, batch, history, fork and continue_from
- #[agent] keys agents and delegates
- Agent::members and Agent::manages run a team flow
- #[agent] key manages
- #[agent] keys members and team
- Agent::handoffs and the handoffs #[agent] key
- Fan out with Graph::parallel and merge with Graph::join
- Add Graph::join_any, Graph::after and Trigger
- Add Graph::approval, Graph::question and BuiltGraph::answer
- Reduce a join's branches into one key with Graph::reducer
- Map a body node over its feeder's JSON array with Graph::map
- Graph runs step durably and memory storage keeps history
- Time travel on BuiltGraph: history, fork, forks, update_state, replay_from
- Graph::switch, Graph::defer and Graph::untracked
- Graph::goto, an agent node that picks its next node
- Graph::subgraph runs a child graph as one node
- Team, Crew and Handoff builders, alone or as a graph node
- Turn the interaction record on from the agent builder and macro
- Set the cache mode, TTL and match from the agent builder
- Set the cache embedder and vectors for similar matching
- Keep similar cache vectors in the sqlite storage file
- Take cache = "off" | "local" | "provider" | "both" in #[agent]
- Add log switches to the agent and graph builders
- Name the debts whose hold got no answer
- Step runs durably and fork a run at any kept step
- Time a 253-item map against a 253-branch fan-out
- Answer a paused child run by its path through the kit and host
- Give each job its tenant's ledger and host limits
- Log every job of a runner in one trace
- Flow TOML parser and validator
- Reducer functions and the GatedTool test helper
- Pattern loader and team route and coordinate modes
- Team collaborate and broadcast modes
- Step shortcuts: agent, parallel, when and feedback
- Apply declared reducers in branch index order
- Per-branch pending writes and restore
- Map fan-out over a list
- Nested fan-outs, any-joins and deferred nodes
- Switch, goto agents and per-node model override
- Delegates in agent nodes
- Subflow nodes
- Untracked state
- Even budget split across concurrent branches
- Fork, edit state, replay point and lineage
- Agent reply fields and sets for handoffs and team tasks
- Fork re-keys live agent runs with AgentRun::fork
- Handoff pattern on goto agents with reply fields
- Team mode tasks as a bounded leader loop
- Log graph runs stepped outside a trace scope
- Keep history, branch writes and fork links in memory
- Keep branch writes and fork links in schema step 3
- Keep model reasoning and send Anthropic thinking back
- Add an interaction record and a response cache to the store traits
- Add a redactor for the interaction record
- Delete vectors by id and list expired cache keys
- Say whether a usage ledger keeps holds in its own store
- Drop the onnx feature and OnnxEmbedder (#192)
- Report what each embed call costs
- Record the embedder that built a vector index (#192)
- Fork an AgentRun and continue from a message
- Agents as tools and delegation tools
- Crew patterns, sequential and hierarchical
- Check tool schemas with our own validator
- Write a redacted interaction record when a persona turns it on
- Keep refused record rows in the checkpoint and retry only the write
- Mark Anthropic requests for the vendor prompt cache
- Send OpenAI a stable prompt_cache_key per agent and model
- Ask Gemini for thought summaries only when the record is on
- Answer identical requests from a local response cache
- Answer a request from the local cache by meaning
- Hold the period room for a spender outside a run
- Carry a handed debt's spend time across member boundaries
- Let a typed tool that runs a member opt out of the held room
- End a ledger hold only when its keys are in scope
- Log runs stepped outside a trace scope
- Turn the process log on by default at level info
- Contract and wiring for flows, stores and delegation
- Crew_report and team_triage examples on the host runner
- Add the parallel kill example
- Derive tool argument schemas in troupekit-macros, drop schemars
- Export Team, Crew, Task and Handoff from the kit, its prelude and the facade
- Report and price provider cache reads and writes
- Add per-slot store setters and Storage::postgres
- Give tenant views a queue that never claims
- Add the logs command to read the process log

### Changed

- Open only the log files about to be deleted
- Skip the clock for an event no output takes
- Step the category counters without a deprecated atomic call
- Search only secrets that fit the text, and lend them
- Give the waits of stderr their own file
- Mark ToolContext and ToolOutput non_exhaustive
- Share the URL origin split between crates
- Open an up-to-date file without taking the write lock
- Share the vector index write steps
- Check k and filter size in one place
- Indent the shared write closures
- Separate vector query logic
- Compute a lease end and token in one place
- Write a spend hold and its keys in one place
- Drop the unused integer parameter type
- Fold the Anthropic event wrapper into its decoder
- Build the API-key header in one place
- Share the catalog's selector split and key check
- Share the image URL and cache key across the OpenAI wires
- Decode Anthropic body usage with the stream decoder
- Release a spend hold in one place
- Fold streamed thinking text in linear time
- Write each try-again loop once
- Keep a routed call's future small and compare its whole span in the test
- Name the schema rule tuple
- Share the repeated agent key arms and mode parser
- Skip struct and field visibility in one place
- Drop the integer branch kind_of_name already covers
- Build chain tables with the flow helpers
- Finish both subgraph kinds in one place
- Build team and handoff files with the pattern helpers
- Share the small text, pointer and input helpers
- Pick the key and transport in one place
- Keep trace categories as a plain set
- Drop an unused lease argument
- Restore and check a kept run in one place
- End a paid run with a failed store in one place
- Scan each out-edge once in the cycle check
- Build branch snapshots only when a store keeps them
- Group call_tool's node arguments and name the reply maps
- Check 0.1 and 0.5 nodes with one function
- Check the shared header keys without a TOML round trip
- Build pattern switch, join and human nodes with shared helpers
- Keep one copy of the range check, node cap and TOML error helpers
- Share the search scope checks
- Split the logs command into file, line and text modules
- Keep non-blocking open values for macOS and 64-bit Linux only
- Keep line reading with the log printer
- Keep the opening of a log with the logs command
- Keep the trace scan with the other file reading
- Make RunId our own 16-byte id and drop the uuid crate
- Keep each owed entry and its spend time in one struct
- Write the cap helpers once
- Share nonblocking file flags and test invariants

### Fixed

- Accept const blocks in trace and trace_span arguments
- Do not count a log file's own header as a session
- Write a trace's header before any of its records
- Give one event the same time in every output
- Count the fields lost from a replayed span start
- Remove a log file whose header cannot be written
- Refuse a default log folder that others control
- Give a forked child its own log
- Keep the log folder of the parent in a forked child
- Pass the wasm32 lint when a header fails
- Give the log every category and leave the trace file as it was
- Take content only from the tracer that owns the sink
- Close the ancestor's log file in a forked child
- Do not make a forked child wait on a half-set log slot
- Give a sink's records the id of its header
- Merge only the secrets a scope does not have yet
- Count span ids once for the whole process
- Count live categories without a lock a forked child can wait on
- Keep content out of an outer sink that refused it
- Remove an inner tracer's secrets from outer scope records
- Hang a span under a parent that is read after it
- Read 0, false, no and none as off in TROUPEKIT_LOG
- Learn each entry's secrets as one group
- Keep secrets under 8 bytes to their own tracer's scope
- Learn a group again when its claimed slot is still empty
- Start no log file for a closing record
- Write a run's header into a forked child's log file
- Never let a warning wait for a stderr nobody reads
- Keep warnings when no file descriptor is free
- Do not add up waits behind a slow stderr reader
- Count lines stderr did not take and keep one-time notices
- Cut a long line on stderr so a pipe takes it whole
- Limit the sum of all callers' waits for stderr to 50 ms a second
- Keep a refused one-time notice and try it again with the next line
- Stop waiting once stderr refuses the notice a line stands behind
- Count a notice that stderr takes only in part as left out
- Try a refused stderr notice again without waiting for a line
- Try a refused stderr notice again after at most 4 seconds
- Append only to a private regular file that is the one checked
- Redact more secret field names and unclear URL authorities
- Tighten the checks on a trace file opened for appending
- Redact more field names and unclear URL hosts
- Match field names without separators and keep encoded relative paths
- Withhold a relative first segment that holds an encoded at sign
- Write the log file on a thread of its own, not the caller's
- Let each last footer wait for the disk until one wait runs out
- Give errors a wait budget that no other record can spend
- Let every footer wait for the disk, also with other traces open
- Fail the whole check when it goes too deep
- Keep the schema check macro on the 2021 expr fragment for edition 2024
- Tell why a web request failed in the log
- Index the response cache by hash, not by request bytes
- Take the 0.4.1 step 3 and move the 0.5 steps after it
- Create the record-once op table only when missing
- Keep leases on runs no worker queued private and renew leases
- End a hold only when its keys are in scope
- Make ledger hold ids unguessable
- Give store failures a reason and withhold error text
- Keep a vector index name out of the log
- Answer NotFound for a lease of an unknown job on any shard
- Refuse a tenant for a run saved before it on any shard
- Keep tenants off untenanted run data and other tenants' names
- Claim a run's owner at its first untenanted write
- Renew leases through the shard that holds the job
- Report a lazy store's renewal from its first shard
- Reword link_fork mismatch advice
- Refuse adopting a child with unowned default-shard data or a keyless derived id
- Share one tenant ledger across a tenant's jobs
- Share one tenant ledger per inner ledger in a process
- Fail a job whose stored limits leave its tenant
- Name the tenant wrapper table type
- Keep a tenant's ledger alive while its provider lives
- Log a failed claim on one shard as an error with its reason
- Log a dead shard once, not at every claim
- Give a tenant ledger its own id over a ledger that keeps holds
- Refuse url with host or port, cap history bytes before fetching
- Break HNSW ties by key and say the index is approximate
- Hold spend in the database through the ledger trait
- Keep expired holds 30 days so a retried settle never records twice
- Keep a released hold so a restored settle counts once
- Put the 0.5-only store crates on the workspace lints and rust-version
- Link the Postgres and shard store crates to the docs site
- End a debt hold with its last key and a settled hold's keys
- Lock the debt hold before ending it after its last key
- Lock the hold row before its keys when settling
- Record a settled hold once on retry
- Pass the release_within scope without a wrapper closure
- Keep checkpoint error text out of the log
- Assert that a hold names each key once
- Notice a dead connection within a minute
- Hold the branch column to u32 and keep the url out of test output
- Never give a call hold the expiry of a debt
- Refuse a hold that a clock at its end cannot expire
- Charge Anthropic cache writes at the write rate
- Keep the cache-write TTL split across an Anthropic stream
- Return the reply's own usage from a plain retry or fallback call
- Say a plain routed call returns the reply's own usage, and never bill a route below it
- Bill an unconfirmed embed price at the highest confirmed one
- Hold the route daily cap in a ledger that keeps holds
- Release a route ledger hold in the write's own task
- Release a route charge's ledger hold once its own spend is written
- Bill a cold cache write on a cut-off reply to a cache-marked request
- Bill the cold write only on a cut-off reply that reported nothing
- Write held route spend per hold, at most once
- Build embedding_price only with the embeddings feature
- Trace a failed release of a free route call's store hold
- Bill a request whose send failed after it may have left at its bound
- Merge the split-seen usage check into one let chain
- Bill a connect error unless we know no byte left
- Keep cache-write tokens across message_delta
- Bill cache writes not labelled 5m at the 1h rate
- Reserve a route's free local target when a parent prices it
- Bill the bound when a Responses stream fails after output with no usage
- Retry only transient Responses API error codes
- Bill the usage a failed Responses stream reports
- Bill the bound when a Responses stream fails after reasoning started
- Bill the bound when a failed reply reports partial usage
- Bill the bound when a declared error reports partial usage
- Bill the bound when a stream fails before its final usage
- Reject a long cache write rate below the input rate
- Never bill 12-hour cache writes below the reported breakdown
- Bill 30-minute cache writes when only their breakdown is reported
- Make an invalid long cache write rate unrepresentable in a model row
- Bill an unknown cache write ttl at the long rate
- Bill the bound for any stream that fails after output
- Count only ttl keys as cache writes
- Bill unlabelled cache writes at the long rate
- Never price a long cache write below a short one
- Count an error chunk's content and non-empty metadata as output
- Bill lifecycle output and the usage an error chunk carries
- Never let an error's usage lower the bill
- Merge an error's usage in the costlier direction per count
- Refuse a catalog price order the billing cannot bound
- Normalise a price only by raising rates
- Return Responses refusals as refusals and assert stream true
- Keep each reported Responses count on a failed reply
- Tell a partial zero usage report from no report
- Price the merged error usage and keep reported cache reads
- Bill an error body that carries output in any protocol
- Ignore an error that reports no usage when billing
- Price a route's view at its costliest target's cache rates
- Bill a failed embedding batch that left the machine
- Tie a route reservation pool to its live ledger
- Record a route call under the day it was admitted
- Keep the path of a model address out of plain trace fields
- Give a failed model call a reason in the log
- Give retries, fallbacks and a route with no answer a reason
- Record why a hold release or spend write failed, in the call's scope
- Record failed ledger writes once per pass
- Record a failed hold release in the trace of its own call
- Count a route charge once when its write answer is lost
- Log all the spend a route owes while a write fails
- Name a refused route key when a capped route sends no remote call
- Ask a route's ledger once for its key without a cap too
- Ask a ledger for the route key once, and again after a refused write
- Start the timer of an uncapped route's ledger read only when it waits
- Decode the team string before matching its mode
- Pair member results with calls of the same turn
- Map takes a list feeder and can start a graph
- Trace BuiltGraph::answer like resume
- Team and handoff flows take the leader's retries as max_retries
- Refuse a team member with its own checkpoint storage
- Refuse an explicitly empty delegates set at build
- A step fed by an any-join must take Option for each branch
- A team leader without retries keeps the team flow default of 5
- A flow-built graph declares its input as a string
- Build without the knowledge, local and sqlite features
- Refuse a private agent with a member that is not private
- Refuse an on-device team agent until teams load one
- Share the leader's route ledger with team members
- A built agent used as a tool reports the network unless private
- Say an untracked key is why a step must take Option
- Feed a subgraph whose flow table has no edges
- Give a streamed run the record and response cache stores
- Continue_from and fork refuse another agent's run and keep the persona budget
- Apply the agent's current limits when a team run resumes
- Resume a team under the limits a new team run starts with
- Stream refuses a team agent instead of running its leader alone
- Team and graph members checkpoint to the durable store, and team steps keep branch writes
- Refuse an edit of a run the graph is stepping in this process
- History and forks refuse a run another workflow or agent started
- Hold a graph run from before its load until its steps end
- Never report a graph run ended while its cost is owed
- Hold the user's room while a build ingests knowledge
- Record a build's ingest spend batch by batch
- Keep a step tool's spend and handed debt when wrapping its output
- Keep a team run stepping while it owes after it ends
- Name the owed debt when a graph or team run hits its step cap
- Retry and trace a failed release of the build's room hold
- Take the process-wide claim before editing a run
- Accept a job queue for custom storage and a lease length for graphs
- Lease a graph run's job while a graph steps or edits it
- Take and end a graph run's lease on the detached task
- Lease agent and team runs on the detached task
- Apply sqlite_with durability and key, refuse a key without sqlcipher
- Keep team members and store cleanup under the run's lease
- Lease kit graph and agent runs for 30 s by default
- Keep delegate members of graph and agent runs under the run's lease
- Skip prune and branch-write drops on a lost lease
- Name the run in a failed team step's error
- Record each ingest batch once under its own op
- Refuse a team member persona that turns on its own tracing
- Name team and handoff pattern nodes by persona
- Checkpoint storage-less delegate members in the leader's store
- Reserve a try for free targets whose failures carry usage
- Box the leased work of a streamed run so a debug stack does not overflow
- Bound the admission-hold release wait to one retry
- Cap member builds across the tree, refuse a second team mode, share one SQLite handle
- Refuse a self-listing agent and panic on an agent fn cycle
- Reschedule a taken-over lease on the queue clock
- Order every price before billing, not only catalog loads
- Key the agent cycle guard by each definition
- Refuse only a provable self reference
- Share a route's cloud reservations across routes on one ledger
- Open the trace file once for an agent with members
- Scrub the model keys of members from the trace and the log
- Count a repeated model key once in the secret limit
- Warn when the log cannot start
- Build tool members under the leader's log setting
- Refuse a log setting on a node, subgraph or team member
- Keep a law file path out of the log
- Trace started, windowed and forked runs like run
- Keep the log off while a run steps when the code says so
- Keep the trace scope for the runs a batch spawns
- Tell the trace around a finished agent its model keys
- Tell the outer trace a finished graph's model keys
- Give each run of a quiet agent its own key list
- Keep the log off for a graph whose keys cannot be scrubbed
- Replace the agent key in error messages of a caller's model client
- Give failed stream setup and budget release records a reason
- Make members follow the leader's log setting and keep the over-limit warning
- Say on logging that members follow a leader without a setting
- Read the named key variable for a model alias too
- End a dropped run's root span where its work ends
- Log a dropped run that owes money as failed
- Log a dropped short window of a run that owes as failed
- Draw a debt's id before the first try
- Refuse an untracked node that feeds a map
- Preserve settlement identity across lost writes and cancellation
- Expose the ingest admission hold for manual reconciliation
- A store that keeps failing after paid work fails the job
- Only a run the ledger still refuses keeps retrying past the paid-try cap
- Keep InMemQueue leases on runs no worker queued private
- Keep a failed private InMemQueue lease private
- Renew a job's lease while its step runs and save nothing once it is lost
- Fail a job once on a queue that cannot renew leases
- Run each step on its own task
- Keep a failed job failed when its holder dies
- Let one step run per run while a dropped step finishes
- Let one step run per run and lease in a process
- Link a forked run before saving it
- Fail a job whose step panics instead of stopping the worker
- Fail a panicked job with a clean reason and never drop the fail error
- Bound an owing run that keeps panicking and never drop a fail error
- Contain a panic while naming a panicked job's debt
- Fail a panicked job even when the caller drops process
- Hold a panicked step's claim until its job is failed
- Check a job's claim limit and lease around its ledger lookups
- Log each claimed job in its own trace
- Record a panicked or cancelled job as failed in the caller's scope too
- Log a queue that cannot be claimed, once
- Log a failed run that still owes in the claim that failed it
- Log a job cut off by a shutdown as cancelled
- Report the flow error for nested fan-outs in workflow files
- Count goto edges as join inputs in fan-out validation
- Never compile a read of a key a route can skip
- Read an absent nullable state key as null
- Hand the latest step result on every path past a when step
- Preserve completed reducer writes on retry and validate map items before dispatch
- Reserve an event seq range per restored attempt
- Use the checkpoint sequence when a store declines a branch reservation
- Gate per-node model overrides through GraphIo::allow_model
- Keep a flow's shared budget split when it runs as v1; fix three stale tests
- Refuse an untracked set beside a tracked whole reply
- Update_state cannot change what a human approved
- Reducer::reduce returns an error for bad write order and hides values
- Kept agent runs must be the branch's own run; map errors hide values
- A losing any-join branch never expands its map
- Update_state cannot change a source of an approved value
- A run's own kept work fits a raised budget
- Approval guard covers map bodies and sets writers
- Type handoff receipts as a list of reply objects
- A child's scheduled retry keeps the parent retrying
- A retryable child failure makes the parent retryable
- Child flow nodes get the full setup checks at start
- Keep a child flow's progress in a durable parent step
- Refuse an agent that writes or sets an untracked key
- Freed budget resumes a budget-paused subflow
- One branch may write several reducer keys
- Update_state waits for recovered branch results
- Tasks leader reads every earlier pass's results
- Tasks runs at most max_iterations leader passes
- Tasks leader reports only this pass's work in finished
- Every queuing call waits for recovered branch results
- Recovered branch results survive stop and retry
- Recovered branch writes survive every step bump and restart
- Match kept branch writes by a stable slot, not index
- Drop branch writes after each save; say so in step_durable
- Refuse human_input on a crew task inside an async span
- Refuse a pattern node id over 64 characters at its field
- Report a trigger-only step on steps[i].trigger
- Min, max and sum reducers keep integers exact
- Check a stored flow again when a checkpoint loads
- Distinct switch labels may share a destination
- Gated test tools leave on cancel and finish after the reply
- GraphRun::flow keeps a non-default budget split
- Update_state as a node accepts a key the node sets
- Update_state refuses a key a pending kept result writes
- A step bump on a run loaded without restore keeps its kept step; add Runner::update_state
- Keep untracked values out of failure text
- A durable step keeps each finished branch of a child step
- Cap tool node spend at the remaining run budget and charge it to the run
- Charge every tool branch's spend before a failed branch ends the step
- A child made during a re-run step reads its kept writes; a saved parent drops settled child writes
- A child run keeps its id across a step bump before the re-run
- A kept child write from a changed flow fails the retry by name; drop_kept gets past it
- Drop_kept removes the writes of the children the dropped attempt made
- A child that takes another child's kept slot fails the job by name
- Cap tool branches from the free budget under an even split
- Drop kept child results in the escape and trace a dropped kept write
- Skip a moved child's run ids ahead when it makes child runs
- Read the trace keys in flow files
- Refuse a kept write that matches no branch instead of rerunning into it
- Dropped kept results keep their usage in the run total
- Cap handoffs by goto moves, not by steps
- Run delegated members under the graph's period caps
- Tighten a kept agent or child run to the branch instead of refusing it
- Owe and settle the cost of agents inside child flows
- Carry kept results past a settle-only step bump
- Drop a child's own children before counting its dropped usage
- Key node agent run ids on the agent count alone
- Keep tool node spend the ledger refuses owed and record only what a tool hands over
- Move running agent and subflow branches to the period keys raise_budget sets
- Lower a restored agent branch's caps to its persona's current budget
- Refuse a steps or crew when on a key that is not bool
- Check a when key by its parsed type, not its spelling
- Answer with the last task without when when a crew skips its last task
- Skip an owed agent branch whose kept write already recorded the cost
- Record owed spend in the step that ends a run and keep an owing done job
- Carry a kept tool result's refused spend in its kept write
- Retry a running graph's owed tool spend at each step start
- Retry a running graph's owed tool spend at each step end
- Settle a stopped run's pending kept tool debt once
- Skip a lost owed slot and move a dropped run's kept tool debt
- Keep a dropped kept run's debt and clear its restored run's
- Refuse a kept debt whose record-once op is empty or too long
- Hold a refused handed debt's in-process room until the graph records it
- Make two restores of one step conflict on the seq reserve
- Keep a tool node's in-process hold while its own spend is owed
- Fail an owing job after a day of tries and name its debt
- Name the run's debt when a graph run's owed tries run out
- Carry a restored step's kept writes past a crossed tool hold
- Keep caps_read out of the checkpoint so every load re-reads caps
- Re-run a dropped kept agent step under a new agent id
- Skip a child's agent ids ahead before re-running its dropped step
- Leave agent debt to the step after the one that took or stepped it
- Refuse a human node in a child flow at setup
- Settle what a run owed once it lost its lease
- Settle a held entry by its hold only on a ledger that records holds once
- Record a handed member debt under its op so a landed write counts once
- Give SimpleGraphIo a member checkpoint store
- Answer human nodes in child flows, recheck reloaded children, hide bad switch values
- Refuse a checkpoint that pauses on a node that is not human
- Route a human answer to the child run that asked
- Stop nested members when a graph or team run is cancelled
- Bind a graph agent node's run to its tenant
- Require a flow child's derivation key instead of scanning for it
- Refuse a nested flow child without its key instead of panicking
- Keep an agent run's derivation key in its checkpoint
- Load a checkpoint whose agent branch predates the key
- Elide a needless lifetime
- Resume a pre-0.5 agent branch that has no derivation key
- Refuse a derived agent run that lost its derivation key
- Refuse a child whose key does not derive its id
- Bind agent runs through the io store when stepping without one
- Collapse the io-store adoption guard for clippy
- Refuse a paid tool node once the run cap is spent
- Withhold budget keys of a taken over run from the log
- Say why a node or job failed in the log
- Log a refused settle as an error with a reason
- Log an owing failed job once and keep its own failure reason
- Keep the max_steps reason after a reload
- Log restored workflow names only when they are valid
- Log tool names and edge labels only when they are valid
- Check restored agent runs at every depth and check the trace settings of restored agents
- Refuse a bad kept child result before any branch starts and name the step's whole debt
- Look ahead only at crash-cut child runs and name each debt of a refused step once
- Keep the debts and cost of skipped child runs on a drop, keep unbegun child steps and reserve the first seq slot
- Name the whole debt of a refused restore, visit dropped child runs once and name unread child rows
- Name the debt when no event seq is left and say what restore names
- Name the saved debt when the recovered steps are out of order
- Report a ledger error of a step without a store instead of a panic
- Refuse to retry a run whose child flow failed for good
- Let a run be retried after a ledger outage in a step
- Keep the arguments and key of a failed tool for its retry
- Let a final failure win over a retryable one
- Report a nested host failure as one
- Keep every key of a failed run an older version saved
- Repeat a call whose untracked value was never set
- Refuse a checkpoint with arguments its node does not read
- Save on a pinned call that its arguments were held back
- Repeat the call of a map item under an untracked key
- Keep a null map result over a reload and refuse an untracked body result
- Take untracked only on a step whose output can stay unsaved
- Refuse a child flow that returns an untracked key
- Refuse to load a run inside a child that returns an untracked key
- Preserve tool identity and refuse lost inputs on retry
- Keep original inputs when retrying a stopped step
- Keep approvals current and honor new writes on retry
- Defer answered branches until interrupted calls replay
- Read one kept step with CheckpointStore::at; fork uses it
- Fail jobs on errors no retry fixes; restore_dropping_kept escapes a refused kept write
- Find a card or IBAN the redact regex matched with a neighbour
- Count only paid tries, durably, and keep the job of a run that owes
- Keep unrecorded ingest spend counted as a durable debt
- Pair each ingest debt hold with its key and settle it with record_held
- Let a job queue renew a lease it holds
- Add a lease keeper that renews a held lease while a step runs
- Let a job queue say whether it renews leases
- Let a job queue say when a live lease ends
- Report the time a live lease has left on the queue's own clock
- Record every entry a lost run owed and trace how
- Keep a failed private job's failure across a dead holder's lease
- Bill nothing for a refused connection
- Keep a done job when its holder ends a lease
- Cap in-memory blobs like the durable stores
- Never end a debt hold through release_within
- Say why an in-memory checkpoint save failed
- Log successful checkpoint saves and loads at debug
- Keep a lease through a queue outage shorter than it
- Take every u32 branch index so a restored run can step
- Ask the store before a lease is given up
- Keep a lease another caller renewed
- Renew sooner after a failed lease renew
- Give every clone of a tenant ledger an id of its own
- Hold a debt once when its first answer was lost
- Bill an embed reply that fails after the vendor charged
- Give a failed search, ingest or memory tool a reason code
- Quote and write out log text that could mislead a reader
- Count an unmatched log end record as a bad line
- Bound the scan for a second trace in logs
- Accept every record the log writes and refuse overfull lines
- Open a log once and read only a regular file without blocking
- Choose log files by owner and real date and name each one read
- Report a log or folder that cannot be read while following
- Follow every successor of one listing before listing again
- Write out blank and tag characters in log output
- Flush followed output after each chunk that is read
- Look only at successor names while following a log
- Skip hard linked and far future files when searching for a log
- Read only the file that was listed
- Refuse another user's log in a folder that was not named
- Say that the log stays on when its variable is mistyped
- Name the log files that troupekit logs skips
- Name a log skipped while following after many others
- Assert the budget layer of a capped member and full docstrings
- Sort team state keys instead of assuming map order
- A fork cut keeps every tool call's result
- Refuse a fork cut that leaves a tool call without its result
- Check only the exchange a fork cut lands in for missing results
- Cap member runs at the caller's remaining run budget and charge their spend to it
- An even split reserves what a branch without a share may still spend
- Count delegated member spend in the caller's run cap and ledger
- Record delegated spend once when caller and member share a ledger key
- Refuse a spend total above i64::MAX on every ledger instead of clamping it
- Charge Anthropic 1-hour cache writes at twice the input price
- Apply builder record and cache settings to TOML agents too
- Compare only the latest user message by meaning
- Keep owed spend with the parent when a run forks
- Bill every embed call to the run and the ledger
- Hold member runs to the caller's period limits
- Leave a member's unrecorded keys to its caller
- Cap the cache embed and refuse unconfirmed embed prices
- Give a restored member the current member limits
- Derive node agent run ids so a restore makes the same id
- Delete cache vectors whose entry expired
- Delete the vector of every expired similar entry
- Hand over a member's owed spend per key and keep refused tool spend owed
- Owed entries keep their hold id and record through record_held
- Save a member that hands over its debt at its next step
- Reset turn and retry counters on a fork cut at a message
- Refuse an all-when crew only for process sequential
- Keep judge evals off the local response cache
- Admit the cache embed before the model call
- Key the local response cache on the user and scope keys
- Bound every pre-flight estimate by a cold cache write
- Move a left branch's owed cost into the parent run
- End a handed debt's hold even when the member still owes
- Cap tool spend by the period room as well as the run room
- Embed one user text once per run for a lookup by meaning
- Carry a failed paid embed's cost on EmbedFailure
- Record an ingest billed past its held room in full
- Carry the hold id with a debt a tool hands its caller
- Hand a member's hold over with its debt instead of releasing it
- Settle a kept agent run's own debt and never its restored run's
- Keep a dropped agent's in-process holds with its moved debt
- Keep a handed debt's in-process room held until the caller records
- Record a kept tool debt once by its op after a lost save
- Hand a stored member's debt again when its caller reruns the call
- Hold each paid tool call's cap under the period caps while it runs
- Cap a member run by the caller's run share, not its period room
- Count a tool step's paid spend before its record can fail
- Leave zero cache counts out of serialized usage
- Record a restored member's handed debt before it steps
- Clear the two clippy errors of the 0.5 integration
- Drop handed entries once recorded or past the hold retention
- Leave handed debt to the caller on a ledger that may count it twice
- Age a handed debt from its spend, not its hand-over
- Assert a taken-back entry was kept when the ledger keeps handed debt
- Build the hand-over time with then_some for clippy some_filter
- Cap a taken-over spend time at the caller's take-over time
- Record a saved hold-less debt once by its step-start op
- Refuse a bad record-once op in with_op instead of panicking
- Check every record-once op before any write
- Keep an owed entry's op when a step is cut inside its settle
- Take the next step after settle_owed's settle returns
- Record each call's cost under its own saved record-once op
- Carry a call's record-once op through a member hand-over
- Refuse a checkpoint whose saved owed op is out of bounds
- Make the merged 0.4.3 examples and decode text true on 0.5
- Answer with a finished member's result once its debt is handed over
- Keep a member's Retry unless only its handed debt held it
- Bill a model call whose step was dropped
- Count a dropped call in owed debt and keep its hold
- Bill a dropped call under the keys it was admitted with
- Keep a dropped call's cost in a forked child's usage
- Record a hold-less owed entry once under its own op
- Bound the in-memory ledger's record-once ops to 30 days
- Satisfy clippy in the hold-less owed op
- Bill OpenAI 12-hour cache writes at their documented rate
- Stop a member run when its leader is cancelled
- Settle or refuse a member's debt under its own ledger key
- Pass the stop flag to a member's own members
- Save a member after each debt settle try
- Bind a derived child run to its parent's tenant
- Restore a member after a failed hand-over save before settling
- Adopt a child only under the run it was derived from
- Count a held bound as spent when a reservation drops in a panic
- Bind a pre-0.5 agent run to its parent's owner
- Key a panic-kept hold by a ledger id that is never reused
- Key panic-kept holds by a full ledger id
- Make the release_within scope accept any key lifetime
- Refuse a paid tool node when its period cap is spent
- Refuse a member on another ledger that settles from a stored run
- Refuse a paid tool once the run cap is spent
- Bound the spent cap check by the admission timeout
- Write the trace file inside a scope that only logs
- Withhold embed error text from the log
- Withhold a made up tool name from the log
- Give a forked run its own log trace
- Give each failure in the log a fixed reason code
- Keep step futures off the stack so two-level delegation fits with the log on
- Log an unverified price refusal as unverified_price, not over_budget
- Log a restored persona's name only when it is a valid one
- Log a law that held at debug
- Log tool names and judge selectors only when they are valid
- Refuse a cache TTL past the clock before any model call
- Refuse a judge eval no persona file may declare
- Refuse restored states a step would panic on
- Warn about a shared cache without naming the persona source
- Keep an invalid run name out of the trace file header
- Log a model id only when it is valid
- Keep the model names of a fallback chain in the log
- Refuse of a restored run only what a step cannot run, and name its owed spend
- Name a refused run's whole debt once and quote no saved trace setting
- Say a refused run's debt is what the checkpoint lists, not what the ledger lacks
- Refuse a saved owed op out of bounds when it is parsed
- Give every shipped ledger an id that is never reused
- Name and keep a debt whose saved op is out of bounds
- Let callers of one store that keeps holds admit side by side
- Give every clone of a store a ledger id of its own
- Keep only .jsonl trace file names in saved runs
- Refuse a capped paid call on a ledger with neither holds nor an id
- Bound nested tool stack use
- Require ledger support before replaying ingest payments
- Goto test reply carries reason; docs say steps are capped
- Keep carried branch writes across save, drop them explicitly
- Fail the course examples when their claim does not hold
- Fail the shared-budget and team examples when the cap does not hold
- Let the team cap stop the first run between members
- Read every peer line and clear the clippy errors
- Check the shared budget survives a reopen, not a second pause
- Bound the example runner's spend under the e2e cap on 0.5
- Runner edits hold the run's job lease, so no worker step is lost
- Give a member without a store a fresh run id
- Refuse job leases under a 1000 ms floor instead of panicking
- Raise every sub-floor job lease to MIN_LEASE_MS
- Clear the clippy 1.100 lints edition 2024 raises in 0.5 code
- Default the store to a private per-user folder
## [0.4.7](https://github.com/ChaoticQubit/troupekit/compare/v0.4.6...v0.4.7) - 2026-12-12

### Changed

- Poll only the woken futures in join_all

### Fixed

- End a run span failed when the run is dropped early
- Record the error kind on a failed job span
## [0.4.6](https://github.com/ChaoticQubit/troupekit/compare/v0.4.4...v0.4.6) - 2026-12-10

### Fixed

- Keep error text out of traces with content off and scrub a value only up to its cut
## [0.4.4](https://github.com/ChaoticQubit/troupekit/compare/v0.4.3...v0.4.4) - 2026-12-09

### Changed

- Encode a declarative path segment without percent-encoding
- Replace futures-util with an own join_all and BoxFuture

### Fixed

- Charge Anthropic cache writes at the write rate
- Price huge Anthropic cache writes without wrapping below the count
- Write the trace spans of streamed agent and graph runs
- Open the root span of a streamed run before its setup
- Restore versioned dev-dependencies and publish them in phases
## [0.4.3](https://github.com/ChaoticQubit/troupekit/compare/v0.4.2...v0.4.3) - 2026-12-02

### Changed

- Make migrate's lock-free path text-identical to 0.5
- Name the parked spend snapshot type

### Fixed

- Open a file that has usage_op without the write lock
- Skip the migration lock on a file at the latest version
- Keep record-once ops for the hold retention, as holds are
- Read parked route spend under the reservation lock again
- Bill a priced host model's failed call at the request bound
- Return the reply's own usage from a plain retry or fallback call
- Write held route spend per hold, at most once
- Park a reused hold id's spend as loose spend
- Bill a request whose send failed after it may have left at its bound
- Mark the llama.cpp extern blocks unsafe for edition 2024
- Run the model-dir env test in its own test binary
- Move the tk_llama shim to the llama_batch_ext API
- List tk_decode_batch's -1 cases in its doc
- Say tk_ctx_n_batch is capped only with causal attention
- Hold a route's cloud call in the spend store across processes
- Bill a failed call of any model at least its bound
- Release a cancelled route call's store hold on drop
- Link every crate to the docs site as its homepage
- Read a route file without blocking on a named pipe (#104)
- Refuse one named local agent with two sampling settings in a graph (#105)
- Refuse a graph agent node whose persona turns on tracing (#151)
- Give each env-setting kit test its own test binary
- Add UsageLedger::record_once with a record default
- Embed unchanged files again after the embedder changes
- Record a call's cost and end its hold as one ledger step
- Take the settle turn on the ledger a kept hold was admitted on
- Assert a run's kept holds share one admission ledger
- Record an op once per key and keep usage_op on a version 3 file
- Refuse a record-once op outside 1 to 512 chars before any write
- Record a hold-less owed cost once per saved step
- Keep an owed entry's index when a step is cut inside its settle
- Take the next step after settle_owed's settle returns
- Build with Swift tools 6.3 on Xcode 26 until Xcode 27 links aws-lc
## [0.4.2](https://github.com/ChaoticQubit/troupekit/compare/v0.4.1...v0.4.2) - 2026-12-02

### Fixed

- End a hold whose caller stopped waiting
- Pass join_failed without a closure
- Claim a run in this process before stepping it (#136)
- Budget a routed call for its targets' extra calls
- Tell a budget pause held by another call from a spent cap
- Bound a capped admission by the ledger's admission timeout (#86)
- Pin a stale read as held and say a held pause can clear
## [0.4.1](https://github.com/ChaoticQubit/troupekit/compare/v0.4.0...v0.4.1) - 2026-12-01

### Fixed

- Start a hold's expiry when its write runs
- Keep reported usage for an error the provider declares
- Bill the search allowance on failed metered and routed calls
- Bill an accepted unary reply with no stop at the bound
- Bill a declared unary error the usage its body reported
- Stop retrying a route refused by the daily cloud cap
- Bound the spend estimate's input at one token per byte
- Bill an accepted reply that is cut off at its bound
- Hold a call's worst case in the store so other processes see it
- Hold a route's daily cloud cap at the input bound
- Keep a call's hold and cost until the ledger records it
## [0.4.0](https://github.com/ChaoticQubit/troupekit/compare/v0.3.2...v0.4.0) - 2026-11-30

### Added

- Load agents from persona TOML
- Start runs early and resume them in bounded windows
- Graph events, start and bounded resume windows
- Stream an agent run's events through a bounded buffer
- Stream graph runs through the same bounded buffer
- Name the catalog vendor of an agent's model for the neutral layer
- Name an agent's model selector for the neutral layer
- Add model_client, transport and events keys to #[agent]
- K24 Knowledge::allow_remove_all forwards to the ingest guard
- Parse a RunId from the text it displays

### Changed

- Share RunStream behind &self for concurrent readers

### Fixed

- Evaluate the category once in trace macros
- Scrub trace names before the cut, refuse tracers built inside a sink, guard sink flushes
- Keep field names unique after redaction and the cut
- Check existing files before appending, keep the marker inside the file limit, stop on a failed write, cap memory sink bytes
- Bound viewer memory, validate JSON numbers and whole headers, mark partial and combined traces, cap rows before formatting, measure labels in columns
- Open an appended trace already over its byte limit stopped
- Redact malformed URL authorities, trace the HTTP tool path as content
- Keep relative URL paths out of the trace url field
- Never lower FTS5 secure-delete for other handles
- B4 B5 B6 B7 CK20 preflight, log length, timeout, history bytes
- Q30 vector open rollback, query checks, combining marks, crash test
- Wait for a concurrent first open instead of failing
- Read the store header in one snapshot
- Keep the later offline start on out-of-order failures
- Reread spend across midnight, recheck the cap before a remote fallback, trace fallback and spend only when real (CR4 CR5 CR6 CR7)
- Redact the API key from HTTP status error text
- Reserve an in-flight remote call's worst-case cost against the daily cap (S8 L1)
- Check the daily cap against the spend total under the reservation lock
- Park a routed charge before waiting on the admission lock
- Read parked and written route spend as one observation
- Finish a route spend write and its removal in one task
- Redact the API key before the error detail is cut
- Redact the API key from every failed HTTP model call
- Redact a key that re-forms a match without panicking
- Leave one waiting route spend write when a read holds the ledger
- Route a private request without reading remote spend
- Read parked route spend after the reservations at admission
- Resolve llama source override, watch the whole checkout, skip empty compiler vars
- Number a local tool call above the highest kept local id
- Refuse a local tool call that repeats a member
- Fix(local): clear lock poison, cap every rendered prompt, keep split UTF-8, honour callback stops
The token stream moves to llama/text.rs so its tests run without the
llama feature.
- Fix(local): bound oneOf checks, share literals behind $ref, validate type lists
- type lists are checked whole before a const or enum literal
- oneOf checks its length first, compares literals by canonical set,
  caps enum at 1024 values and reads anyOf/oneOf children as a union
- a $ref that resolves to a literal becomes one shared rule, and
  required names are a set
- Fix(local): hash a cached model once per process before trusting it
A cache hit needed only the declared size, so any same-size file in
the model folder was loaded into llama.cpp. path() now checks the
SHA-256 on first use and remembers the verified file's identity.
- Fix(local): embed with the pooling the model declares
An embedding load keeps the GGUF's pooling and reads the pooled
sequence vector for mean, CLS and last pooling; a model with no
pooling still averages its token rows, and rank pooling is refused.
Chat-only loads keep pooling off.
- Follow https redirects when downloading a catalog model
- Build tool grammars for the knowledge and memory tools
- Fix(local): read a tool call after a leading think block
A thinking model such as Qwen3 opens every reply with a
<think>...</think> block, empty under /no_think. The Auto tool grammar
let a reply start with '<' on its plain-text branch, so the whole reply,
the call JSON after the block included, was free text, and parse_reply
saw a call only when the reply started with '{'. No local tool ran on
the Qwen3 test model.

The tool grammar now lets every branch follow one optional think block
and the plain-text branch can no longer open with '<', so a call after
the block is still held to its schema. parse_reply drops one closed
leading think block on a tool turn before it looks for a call, and the
stream gate waits while a think block is open, then decides on what
follows it, so a call after the block streams no text and a text answer
streams without the block. A turn without tools is unchanged.

Tests (written to fail before the fix, run on CI):
tools::a_leading_think_block_is_not_the_answer,
tools::every_branch_may_follow_one_think_block,
chat::a_think_block_before_a_call_still_calls_the_tool,
chat::a_think_block_before_text_is_left_out_of_the_answer; the text
branch assertion in tools::required_mode_has_no_text_branch follows the
new rule.
- Fix(local): send tool results as tool_response blocks
On the Qwen3 test model a local tool run never finished: after each tool
result the model called the tool again until max_turns (e2e run
46229694455, three rows). The kit rendered a tool result as a user turn
reading "Tool output, JSON encoded: {call_id, content, is_error}".

The chat template in the pinned GGUF (unsloth/Qwen3-0.6B-GGUF rev
50968a4, tokenizer.chat_template) renders a tool message as a user turn
holding exactly "<tool_response>\n...\n</tool_response>", and it treats
any user turn not wrapped that way as the latest query. So every tool
result reached the model as a new question, not as the answer to its
call.

LocalChat now renders each tool result in that form, one block per
result in one user turn, as the template does for consecutive tool
messages. A failed call's content starts with "error: ", and a closing
tag inside tool output is escaped so a tool cannot end its block early.
The tool prompt says results arrive in that block and to call again only
when the results lack something. In the GGUF vocabulary <tool_response>
and </tool_response> are user-defined tokens (type 4), so the
control-token guard, which refuses only control tokens such as
<|im_start|>, lets them through.

Tests (run on CI): chat::tool_results_render_as_tool_response_blocks;
chat::renders_messages_through_template now asserts the exact tool turn
instead of the old call_id text.
- Fix(local): refuse a reply cut off inside its think block
A local reply that ended inside its <think> block, or that the output
cap cut before any answer text or inside a tool call, became a
successful answer holding the raw reasoning. LocalChat now refuses it
with a non-retryable Decode error naming the tokens used and the cap,
since a seeded run would repeat the same cut. A capped reply with
answer text after a closed think block stays Ok with stop MaxTokens,
like a cloud max_tokens stop.

The leading think block is now stripped on every turn, not only turns
with tools, and the stream gate holds it back on every turn too.

The e2e twins max_turns row runs at max_tokens 512 and its tool result
ends with /no_think, since Qwen3 reads the soft switch from the latest
user turn and a tool result is rendered as one. Local rows without the
switch gain it in their instructions.
- Tell TOML agents apart in graphs and refuse instructions_file
- Read instructions_file beside a persona file instead of panicking
- Key graph agents by their TOML persona name
- Refuse a run whose retries are used up before stepping it
- Type a typed TOML agent's graph state by its [output] table
- Keep the run id on execution errors
- Abort the run when a pending finish future is dropped
- Keep the run id on graph store failures
- Scrub the key of a TOML persona agent from traces
- Explicit client runs a local selector without the local feature, empty name is a config error before a local load (CR10 CR11)
- Keep route spend in the Storage::sqlite file by default (CRR35 S8)
- Private agent refuses network tools at build, tools report uses_network
- Fix(kit): report a finished graph run before the resume_for budget
The window loop checked the budget before the run's state, so a done,
failed or waiting graph run resumed with a spent or zero budget came back
as Pending forever. A settled run now takes its one no-op step whatever
the budget and returns Done, Failed or Paused.
- Fix(kit): read a TOML persona's model when loading the on-device model
load_local read only .model(..), so a TOML persona with
model = "local/<id>" never loaded its on-device model, and a TOML
persona with a cloud model plus .local(..) became local only, its model
overwritten by the local id. load_local now reads the same selector as
the rest of the build: .model(..), else the TOML model.
- K10 law files read once and bounded, drive-relative paths resolved
- Fix(kit): skip the saved retry timer when no wait is left
A successful run on a Tokio runtime built without enable_time() panicked
because finish built tokio::time::sleep(Duration::ZERO) before the first
step. finish now sleeps only when a saved retry wait is left, as
resume_for already does. Test: a run on a current-thread runtime with no
timer finishes.
- Fix(kit,e2e): pin on-device sampling with Agent::local_settings
The on-device e2e rows flipped from run to run because none pinned
sampling: .local(..) built its LocalChat with default settings, so every
local row sampled at temperature 0.7, and the agent sends no temperature
of its own. The sampler itself is sound: temperature 0 builds a greedy
chain and the seed reaches the dist sampler.

Agent::local_settings(LocalChatSettings) now sets the settings of the
.local(..) chat model. Every local e2e row, the durable and workflow
local helpers and the turn-limit row run greedy with a fixed seed and
a 1024-token cap so a think block can close, and each assert prints the
full outcome and the model turns.

Unit tests: the kit passes the settings to the device sampler,
LocalChat passes the default temperature and seed to GenParams, and the
llama backend repeats a reply for the same input and seed, across a
reused prefix and a second load.
- Check a law path without blocking on a named pipe
- Fix(kit): let a cancelled stream finish and bill its step in flight
cancel, a dropped finish future and a dropped RunStream used to abort the
run task inside the model call, so the provider billed a call that never
reached run usage, the ledger or the daily cap, and resume sent it again.
They now set a stop flag that the agent and graph loops check between
steps and during retry waits. The step in flight finishes, is billed and
saved, and the run then ends Cancelled.
- Fix(ffi-core): stop a dropped caller's run without losing its billed step
runtime::spawn detached its task when the caller dropped the future, so
a cancelled Swift Task, Kotlin coroutine or Python wait left the run
calling the model until max_turns or the budget stopped it. It now holds
an abort guard. The kit run, resume and resume_for paths of agents and
graphs run their loop on their own task and turn a dropped caller into a
stop at the next step boundary, so the abort never loses a call the
provider already billed. Python waits check for signals every 100 ms, and
the async agent run goes through a stream that is cancelled when the
awaiting task is.
- Use is_multiple_of for the law file size check
- Mark the tool span failed when the tool returns an error result
- K12 graph resume tightens limits like agent resume
- Keep the store-sqlite dev-dependency in the published manifest
- Q30 fact caps race-free and whole facts in the preamble
- Q41 CK12 no-follow open on Windows, FIFO test on known targets
- K16 memory without knowledge needs no placeholder vector index
- Pass removal overrides through troupekit ingest
- Keyboard-operable viewer, tree walks filtered parents, events stay in view, --only and trailing flags work with --html
- Count retries in the run so the cap holds across windows
- Refuse checkpoint trace paths outside the working folder, require .jsonl trace files
- Keep content in nested and runner scopes only when the host and the spec both allow it
- Fix(kit): save the retry wait so the next resume_for window honors it
resume_for returned Pending when a retry wait would pass the budget, but
the wait lived only in the call, so the next window stepped at once and
ignored the provider's Retry-After. The run now carries retry_at_ms in
its checkpoint; resume_for and resume wait out what is left of it, capped
at the longest retry wait.
- K12 resume keeps the retry budget, checks the agent, tightens limits
- Bill each call at the target that served it, keep and retry a failed spend write (E2E2 CRR36)
- Bill a routed call at the target that served it
- Write parked spend on the next read with one writer, cap a reservation at the daily cap, bill-at-served-target unit test on default features (CRR36 E2E2 S8)
- Saturate usage totals and type the host callback failure
- Bill failed calls that reported usage (S8 L1)
- Bill a retried call as the sum of its priced tries
- Bill a routed target at its declared price per try
- Bill host model failures and budget the emulated-tool repair
- Leave a zero retry count out of the checkpoint again
- Reserve a call's worst case under the period caps at admission
- Hold nothing for a zero cost estimate so its release never panics
- Read in-flight reservations before the ledger total at admission
- Take the admission lock per ledger, not for the whole process
- Refuse a call whose reservation would overflow the cap sum
- Keep the cap reservation inside the agent crate and describe it as the estimate
- Charge a key shared by the scope and user caps once per call
- Re-export the kit run types and the tools crate
- Re-export the tools crate and LocalChoice
- Give the offline course agent room to finish its thinking

## [0.3.2](https://github.com/ChaoticQubit/troupekit/compare/v0.3.1...v0.3.2) - 2026-11-29

### Fixed

- Clear the warnings the warnings-as-errors gate exposed
- Clear the clippy lints from the second warnings-as-errors run
- Keep FnTool::new returning Arc<dyn Tool> under an expect
- Name the public API break in the FnTool::new expect reason
- Clear the clippy lints from the fourth warnings-as-errors run
## [0.3.1](https://github.com/ChaoticQubit/troupekit/compare/v0.3.0...v0.3.1) - 2026-11-28

### Fixed

- Skip the native llama build on docs.rs
- Publish context without its dev store and pin the tag commit
- Ship the built-in catalog inside the crates that read it

### Added

- Every crate is published on crates.io with a homepage and docs.rs settings.
- Prebuilt `troupekit` command-line archives for Linux (x86_64, arm64), macOS (arm64) and Windows (x86_64), with SHA-256 checksums, build attestations and a CycloneDX SBOM on each GitHub Release; `cargo binstall troupekit-cli` installs them.
- Contributing guide, code of conduct, security policy, issue and pull request templates.

### Fixed

- The built-in provider and search catalogs ship inside the crates that read them, so the published crates build on their own.
- docs.rs builds `troupekit-local` with the `llama` feature without compiling llama.cpp.

## [0.3.0](https://github.com/ChaoticQubit/troupekit/compare/v0.2.0...v0.3.0) - 2026-11-27 - Thinks offline

### Added

- On-device models through llama.cpp: `LocalModel`, `LlamaModel` and `LocalChat` behind the `llama` feature, local embeddings behind `embed`.
- A local model catalog and download cache that checks each file's SHA-256.
- Tool calls and structured output for local models through grammars built from JSON Schema.
- Routing between cloud and on-device models by policy, network and device state, with private routes that never leave the device.
- Seven new `#[agent]` keys for routing, privacy and on-device models.
- Tracing: spans for agent steps, model and tool calls, graph steps, jobs, store, index, knowledge and memory, with secrets redacted before any sink.
- One tracing switch on `Agent` and `Graph`, and trace keys in persona and workflow TOML.
- `troupekit trace` prints a trace as a tree or writes a self-contained HTML timeline.
- The `troupekit` crate re-exports the kit, trace and local modules.

### Changed

- llama.cpp is pinned by commit instead of tag.

### Fixed

- Local models: streamed text is held until the confidence check passes, the end-of-text token is left out of the confidence mean, and a fixed-length run that cannot fit is refused before prefill.
- Local models: a model call from its own token callback is refused instead of deadlocking.
- Local models: embeddings use the width the context writes, and a model whose embedding and output widths differ is refused.
- Local models: template control tokens are refused and local tool calls are numbered.
- Grammars: literals compare by JSON Schema equality, integer bounds are exact, and only single-token `$defs` pointers resolve.
- Cached models are named by id and digest, a failed download leaves no part file, and the built-in local catalog ships inside the crate.
- llama.cpp builds link a C++ runtime on FreeBSD, OpenBSD and NetBSD.
- A route's daily cloud spend is kept in the agent's ledger, and a knowledge embedder file loads with embeddings on.
- Context limits apply on every route target.
- Trace span fields are bounded, and point events get a minimal interval in the timeline.

### Security

- The default HTTP transport no longer follows redirects, so an API key is never sent to another host.
- Trace URLs drop user info, including URLs with extra slashes or leading whitespace.
- Error text and ledger error detail stay out of traces recorded without content.
- Overlapping secrets are all redacted from trace records.
- Private and local-only routes never ask for cloud credentials.

## [0.2.0](https://github.com/ChaoticQubit/troupekit/compare/v0.1.0...v0.2.0) - 2026-11-26 - Knows your docs

### Added

- `troupekit-index`: exact brute-force search with f16 and i8 quantization, and an HNSW index with filtered search, removals and on-disk pages.
- The SQLite store keeps named vector indexes and BM25 keyword search in the store file.
- Embedding models in the provider catalog and `HttpEmbedder` behind the `embeddings` feature.
- Knowledge: a bounded folder walk for text, Markdown and HTML, hybrid retrieval with reciprocal-rank fusion, and session summaries.
- `ingest_dir` and the `knowledge` feature, with a support-agent example.
- `troupekit ingest` loads a folder into a knowledge scope from the command line.
- `troupekit-kit` and `troupekit-macros`: the `Agent` builder, tools as functions or `#[tool]`, `#[agent]`, and the `Graph` builder for agent and function pipelines.
- Memory and knowledge one-liners on `Agent` and `#[agent]`; the knowledge embedder defaults to the agent's vendor.
- `Graph::ledger` sets one spend ledger for a whole graph.

### Changed

- `ingest_dir` moved to `troupekit_kit::knowledge`.
- `Neighbor` is `#[non_exhaustive]` and is built with `Neighbor::new`.
- `BruteForce::new` is crate-private.

### Fixed

- HNSW: removals repair links through inbound neighbours, the removal count is persisted and reset when an index empties, equal-similarity nodes stay linked, and a re-inserted id clears its pending page delete.
- Quantized i8 components stay finite.
- The store reads the index generation and the hits in one snapshot, publishes a rebuilt generation only after commit, and refuses records whose id another source owns.
- Ingest re-reads files when the origin or chunk settings change, removes sources of deleted files, and fails the kit build when knowledge files fail to ingest.
- `troupekit ingest` checks chunk settings before it opens the store.
- Graphs: each agent keeps its own model binding, one agent name with two prices is refused, a tool is shared only when it is the same instance, and a run with a changed workflow is not resumed.
- Graphs: a `RetryAt` deadline is waited out in full, and a step whose argument cannot take text is refused.
- `#[tool]`: parameters no longer bind to the generated unit struct, `Self` works in tool bodies, and the tool name stays callable inside them.

### Security

- API keys are redacted from embedding error text.
- Deleted chunks are overwritten with SQLite secure delete, on by default, and removed HNSW vectors are dropped at once.
- The folder walk skips non-regular files, refuses a file swapped after the check, and cannot hang on a FIFO.
- An ingest that would wipe or mostly empty a scope is refused.
- An agent's spend limits and ledger are no longer dropped inside a graph.
- Cosine scores are computed in f64, so large vectors cannot score NaN and rank first, and the HNSW search no longer panics on a stateful filter.

## [0.1.0](https://github.com/ChaoticQubit/troupekit/releases/tag/v0.1.0) - 2026-11-25 - Survives a restart

### Added

- troupekit: persona agents, graph workflows and tools.
- `troupekit-store-sqlite`: a durable store with checkpoints (history and prune), a memory log, blobs, a usage ledger and a job queue with lease tokens.
- Optional SQLCipher encryption for the store file.
- The `troupekit` facade crate with `Troupe::builder`.
- `StepStarted` events name the persona.
- `reqwest` is an optional default feature, passed up through agent, graph and host.

### Changed

- `Lease`, `JobState`, `JobQueue` and `UsageLedger` moved into `troupekit-core`.

### Fixed

- The store file is created on every platform, Windows included, before it is opened.
- `fullfsync` is set under `Durability::Full`, and `checkpoint_fullfsync` stays on under `Durability::Normal`.
- The lease clock is read after the write lock is held.
- A message or checkpoint state too deep to read back is refused when written.
- A dangling symlink path returns an error instead of a panic.
- An HTTP timeout is reported as a timeout, not a network error.

### Security

- A versioned SQLite file without the troupekit application id is refused before it is opened for writing.
