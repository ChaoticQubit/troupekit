import asyncio
import json
import os
import pathlib
import subprocess
import sys
import textwrap
import threading

import pytest

import troupekit
from troupekit import aio

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import stub_server

ANSWER = ["Done"]
RUN_SECONDS_MAX = 30
TOOL_NAME = "echo"
TOOL_ARGS = {"text": "hi"}

class EchoTool:
    """A Python host tool that records each call and the thread it ran on.

    Input: an optional exception to raise from `call`. Output: `calls` holds
    `(args, thread_id)` per call; `call` returns the `text` argument.
    """

    def __init__(self, error=None):
        self.error = error
        self.calls = []

    def name(self):
        """Returns the tool name the model calls.

        Input: none. Output: TOOL_NAME.
        """
        return TOOL_NAME

    def description(self):
        """Returns the description shown to the model.

        Input: none. Output: one sentence.
        """
        return "Repeats the text it is given."

    def schema_json(self):
        """Returns the JSON Schema of the tool arguments.

        Input: none. Output: a JSON object with one required string `text`.
        """
        schema = {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        }
        return json.dumps(schema)

    def call(self, args_json):
        """Records the call, then echoes `text` or raises the set error.

        Input: the arguments as a JSON string. Output: the `text` value;
        raises `self.error` when one was given.
        """
        self.calls.append((json.loads(args_json), threading.get_ident()))
        if self.error is not None:
            raise self.error
        return json.loads(args_json)["text"]


@pytest.fixture
def stub():
    """Runs a stub whose first reply calls the echo tool, then answers.

    Input: none. Output: (state, base_url) of the running stub.
    """
    script = [(TOOL_NAME, json.dumps(TOOL_ARGS))]
    server, state, base_url = stub_server.start(ANSWER, script)
    yield state, base_url
    server.shutdown()


def run_with_deadline(agent, prompt):
    """Runs `agent.run(prompt)` on a daemon thread and waits RUN_SECONDS_MAX.

    Input: a built agent and the prompt. Output: (answer, runner thread id);
    fails the test when the run hangs (a GIL deadlock), re-raises its error.
    """
    outcome = {}

    def target():
        """Stores the answer or the exception of one run.

        Input: none. Output: none; fills `outcome`.
        """
        outcome["runner"] = threading.get_ident()
        try:
            outcome["answer"] = agent.run(prompt)
        except BaseException as error:
            outcome["error"] = error

    worker = threading.Thread(target=target, daemon=True)
    worker.start()
    worker.join(RUN_SECONDS_MAX)
    if worker.is_alive():
        pytest.fail(f"agent.run did not return within {RUN_SECONDS_MAX} s: GIL deadlock")
    if "error" in outcome:
        raise outcome["error"]
    return outcome["answer"], outcome["runner"]


def build_agent(base_url, tool):
    """Builds a code agent on the stub vendor with one Python host tool.

    Input: the stub base URL and the tool object. Output: a built `AgentHandle`.
    """
    builder = (
        troupekit.AgentBuilder("helper")
        .model(f"{stub_server.VENDOR_ID}/{stub_server.MODEL_ID}")
        .instructions("Use the echo tool, then answer.")
        .catalog_toml(stub_server.catalog_for(base_url))
        .tool(tool)
    )
    return builder.build()


def tool_messages(body):
    """Returns the `tool` role messages of one recorded chat request.

    Input: a request body dict. Output: the list of tool result messages.
    """
    return [m for m in body.get("messages", []) if m.get("role") == "tool"]


def test_python_tool_called_from_worker_thread_does_not_deadlock(stub):
    """A Python tool called from a tokio blocking thread runs and returns.

    Input: a stub that asks for one echo call. Output: passes when the run
    answers within RUN_SECONDS_MAX, the tool ran once off the calling thread
    with the scripted arguments, and its output reached the model.
    """
    state, base_url = stub
    tool = EchoTool()
    answer, runner = run_with_deadline(build_agent(base_url, tool), "Echo hi")
    assert answer == "".join(ANSWER)
    assert len(tool.calls) == 1
    args, thread_id = tool.calls[0]
    assert args == TOOL_ARGS
    assert thread_id != runner
    assert state.count() == 2
    results = tool_messages(state.body(1))
    assert len(results) == 1
    assert "hi" in json.dumps(results[0])


def test_python_exception_becomes_host_error(stub):
    """A Python exception in a tool reaches the model as an error output.

    Input: a stub that asks for one echo call; the tool raises. Output: passes
    when the run still answers, and the next request carries the exception
    text in the tool result instead of the process crashing.
    """
    state, base_url = stub
    tool = EchoTool(error=ValueError("echo broke: code 42"))
    answer, _ = run_with_deadline(build_agent(base_url, tool), "Echo hi")
    assert answer == "".join(ANSWER)
    assert len(tool.calls) == 1
    assert state.count() == 2
    results = tool_messages(state.body(1))
    assert len(results) == 1
    assert "echo broke: code 42" in json.dumps(results[0])


def test_host_reply_carries_tool_calls():
    """A Python host model can return native tool calls with its reply.

    Input: a `HostReply` with and without `tool_calls_json`. Output: the
    field reads back as given and defaults to None.
    """
    calls = '[{"id":"c1","name":"echo","arguments":{"text":"hi"}}]'
    reply = troupekit.HostReply("x", 3, 1, tool_calls_json=calls)
    assert reply.tool_calls_json == calls
    assert troupekit.HostReply("x").tool_calls_json is None


SETTLE_SECONDS = 0.5
TOOL_CALL_JSON = json.dumps([{"id": "c1", "name": TOOL_NAME, "arguments": TOOL_ARGS}])


class GatedModel(troupekit.HostModel):
    """A host model whose first call waits on a gate, then calls echo.

    Input: the text every later call answers with. Output: `requests`
    counts calls; `entered` is set once the first call waits on `release`.
    """

    def __init__(self, answer):
        super().__init__()
        self.answer = answer
        self.requests = 0
        self.lock = threading.Lock()
        self.entered = threading.Event()
        self.release = threading.Event()

    def id(self):
        """Returns the model id.

        Input: none. Output: a fixed id.
        """
        return "gated"

    def capabilities(self):
        """Declares native tool calls, so the first reply calls echo.

        Input: none. Output: `HostModelCaps` with tools on.
        """
        return troupekit.HostModelCaps(tools=True, json_schema=False, streaming=True)

    def generate(self, request, sink):
        """Counts the call; the first waits on the gate and calls echo.

        Input: the `HostRequest` and its `TokenSink`. Output: a `HostReply`.
        """
        with self.lock:
            self.requests += 1
            first = self.requests == 1
        if not first:
            return troupekit.HostReply(self.answer, input_tokens=3, output_tokens=1)
        self.entered.set()
        assert self.release.wait(RUN_SECONDS_MAX), "the gate was never released"
        return troupekit.HostReply("", 3, 1, tool_calls_json=TOOL_CALL_JSON)


def gated_agent(model, tool, sqlite=None, name="helper"):
    """Builds an unbuilt agent on a gated host model with an echo tool.

    Input: the model, the echo tool (one shared tool for every agent of a
    graph), an optional SQLite path and the agent name. Output: the builder.
    """
    builder = (
        troupekit.AgentBuilder(name)
        .instructions("Use the echo tool, then answer.")
        .host_model(model)
        .tool(tool)
        .max_turns(4)
    )
    if sqlite is not None:
        builder = builder.sqlite(str(sqlite))
    return builder


async def cancel_mid_call(call, model):
    """Awaits `call()` in a task and cancels it while the model call waits.

    Input: a function returning the coroutine, the gated model. Output:
    none; the task ended cancelled, then the gate opened and SETTLE_SECONDS
    passed, longer than the native signal check, for any next call.
    """
    task = asyncio.ensure_future(call())
    try:
        assert await asyncio.to_thread(model.entered.wait, RUN_SECONDS_MAX)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        await asyncio.sleep(SETTLE_SECONDS)
    finally:
        model.release.set()
    await asyncio.sleep(SETTLE_SECONDS)


AGENT_CALLS = {
    "resume": lambda handle, run_id: handle.resume(run_id),
    "resume_for": lambda handle, run_id: handle.resume_for(run_id, 60_000),
}


@pytest.mark.parametrize("name", sorted(AGENT_CALLS))
def test_aio_agent_resume_cancel_stops_run(tmp_path, name):
    """Cancelling an awaited aio agent resume stops the run after its call.

    Input: a started run resumed through `troupekit.aio`, cancelled while
    the first model call waits. Output: passes when no second model call
    is made, and a later resume finishes from the kept checkpoint.
    """
    model = GatedModel("done")
    native = gated_agent(model, EchoTool(), tmp_path / "runs.db").build()
    run_id = native.start("hi")
    handle = aio.AgentHandle(native)
    asyncio.run(cancel_mid_call(lambda: AGENT_CALLS[name](handle, run_id), model))
    assert model.requests == 1
    assert native.resume(run_id) == "done"
    assert model.requests == 2


def graph_calls():
    """Names each async graph call that runs a model step.

    Input: none. Output: name to a function of (aio handle, native handle)
    returning the coroutine; resumes start their run first.
    """
    return {
        "run": lambda handle, native: handle.run("go"),
        "run_result": lambda handle, native: handle.run_result("go"),
        "resume": lambda handle, native: handle.resume(native.start("go")),
        "resume_for": lambda handle, native: handle.resume_for(native.start("go"), 60_000),
    }


@pytest.mark.parametrize("name", sorted(graph_calls()))
def test_aio_graph_cancel_stops_run(tmp_path, name):
    """Cancelling an awaited aio graph call stops the run before its next node.

    Input: a graph `writer` then `editor`, the writer on a gated model,
    cancelled while the writer's first model call waits. Output: passes when
    the editor's model is never called.
    """
    writer = GatedModel("draft")
    editor = GatedModel("final")
    editor.release.set()
    echo = EchoTool()
    graph = (
        troupekit.GraphBuilder("flow")
        .agent("writer", gated_agent(writer, echo, name="writer"))
        .agent("editor", gated_agent(editor, echo, name="editor"))
        .edge("writer", "editor")
        .sqlite(str(tmp_path / "graph.db"))
        .build()
    )
    handle = aio.GraphHandle(graph)
    asyncio.run(cancel_mid_call(lambda: graph_calls()[name](handle, graph), writer))
    assert editor.requests == 0


def test_aio_continue_from_cancel_stops_run(tmp_path):
    """Cancelling an awaited aio `continue_from` stops the new run after its call.

    Input: a started run continued at message 1 through `troupekit.aio`,
    cancelled while the new run's first model call waits. Output: passes
    when no second model call is made.
    """
    model = GatedModel("done")
    native = gated_agent(model, EchoTool(), tmp_path / "runs.db").build()
    run_id = native.start("hi")
    handle = aio.AgentHandle(native)
    asyncio.run(cancel_mid_call(lambda: handle.continue_from(run_id, 1, ""), model))
    assert model.requests == 1


def test_aio_answer_cancel_stops_run(tmp_path):
    """Cancelling an awaited aio `answer` stops the run before its next node.

    Input: a graph `writer`, approval `ok`, `editor`, then `closer`, paused
    at `ok` and answered through `troupekit.aio`, cancelled while the
    editor's first model call waits. Output: passes when the closer's model
    is never called.
    """
    writer = GatedModel("draft")
    writer.release.set()
    editor = GatedModel("edited")
    closer = GatedModel("final")
    closer.release.set()
    echo = EchoTool()
    graph = (
        troupekit.GraphBuilder("gate")
        .agent("writer", gated_agent(writer, echo, name="writer"))
        .approval("ok", "Ship it?")
        .agent("editor", gated_agent(editor, echo, name="editor"))
        .agent("closer", gated_agent(closer, echo, name="closer"))
        .edge("writer", "ok")
        .edge("ok", "editor")
        .edge("editor", "closer")
        .sqlite(str(tmp_path / "graph.db"))
        .build()
    )
    with pytest.raises(troupekit.TroupekitError) as excinfo:
        graph.run("go")
    run_id = excinfo.value.run_id
    assert run_id
    handle = aio.GraphHandle(graph)
    asyncio.run(cancel_mid_call(lambda: handle.answer(run_id, "ok", "true"), editor))
    assert closer.requests == 0


FLOOD_CHUNKS = 3000


def test_blocked_transport_chunk_lets_other_python_threads_run():
    """A host transport blocked on a full chunk queue does not hold the GIL.

    Input: a child process with one runtime worker; one thread runs a
    host transport that pushes FLOOD_CHUNKS chunks, another runs traced
    agents whose Python trace listener needs the GIL on that worker.
    Output: passes when both finish; a `chunk` that keeps the GIL while it
    waits for the reader deadlocks the child until the timeout.
    """
    catalog = stub_server.catalog_for("http://127.0.0.1:9/v1")
    selector = f"{stub_server.VENDOR_ID}/{stub_server.MODEL_ID}"
    script = textwrap.dedent(
        f"""
        import json, threading
        import troupekit

        CATALOG = {catalog!r}
        SELECTOR = {selector!r}
        CHUNKS = {FLOOD_CHUNKS}

        def sse(payload):
            return b"data: " + json.dumps(payload).encode() + b"\\n\\n"

        class Flood(troupekit.HostTransport):
            def send(self, request, sink):
                sink.head(200, request.url, [troupekit.HostHeader("content-type", "text/event-stream")])
                for _ in range(CHUNKS):
                    if not sink.chunk(sse({{"choices": [{{"index": 0, "delta": {{"content": "x"}}}}]}})):
                        return
                sink.chunk(sse({{"choices": [{{"index": 0, "delta": {{}}, "finish_reason": "stop"}}]}}))
                sink.chunk(b"data: [DONE]\\n\\n")

        class Quiet(troupekit.HostModel):
            def id(self):
                return "quiet"
            def capabilities(self):
                return troupekit.HostModelCaps()
            def generate(self, request, sink):
                return troupekit.HostReply("ok")

        class Lines(troupekit.TraceListener):
            def on_record(self, line):
                pass

        troupekit.init(troupekit.RuntimeSettings(worker_threads=1))
        done = threading.Event()

        def traced():
            agent = (
                troupekit.AgentBuilder("traced").instructions("Answer.")
                .host_model(Quiet()).tracing(True).trace_listener(Lines()).build()
            )
            while not done.is_set():
                agent.run("hi")

        tracer = threading.Thread(target=traced, daemon=True)
        tracer.start()
        flooded = (
            troupekit.AgentBuilder("flood").instructions("Answer.").model(SELECTOR)
            .catalog_toml(CATALOG).host_transport(Flood()).build()
        )
        answer = flooded.stream("hi").result().text
        done.set()
        tracer.join()
        print(len(answer))
        """
    )
    try:
        child = subprocess.run(
            [sys.executable, "-I", "-c", script],
            capture_output=True,
            text=True,
            timeout=RUN_SECONDS_MAX,
            check=False,
        )
    except subprocess.TimeoutExpired:
        pytest.fail(f"the child deadlocked for {RUN_SECONDS_MAX} s")
    assert child.returncode == 0, child.stderr
    assert child.stdout.strip().splitlines()[-1] == str(FLOOD_CHUNKS)


LOG_MARKER = "planted-prompt-7f3a"
LOG_CHILD = """
import sys

sys.path.insert(0, sys.argv[1])
import stub_server
import troupekit

kind, calls, marker = sys.argv[2], sys.argv[3], sys.argv[4]
if len(sys.argv) > 5:
    import pathlib

    named = pathlib.Path(sys.argv[5]) if sys.argv[6] == "Path" else sys.argv[5]
    troupekit.set_log_dir(named)
server, state, base_url = stub_server.start([marker])


def configure(builder):
    for call in calls.split(",") if calls else []:
        if call == "on":
            builder = builder.logging(True)
        elif call == "off":
            builder = builder.logging(False)
        else:
            builder = builder.log_level(getattr(troupekit.LogLevel, call))
    return builder


agent = (
    troupekit.AgentBuilder("logged")
    .model("stub/stub-model")
    .catalog_toml(stub_server.catalog_for(base_url))
    .instructions(marker)
    .trace_content(True)
)
if kind == "agent":
    handle = configure(agent).build()
else:
    handle = configure(troupekit.GraphBuilder("pair").agent("a", agent).trace_content(True)).build()
assert marker in handle.run(marker)
assert marker in str(state.body(0))
server.shutdown()
"""


def child_log(tmp_path, kind, calls, variable=None, named_as=None):
    """Runs one logged agent or graph in a Python child process.

    Input: a scratch folder, `agent` or `graph`, the builder calls joined by
    commas and an optional `TROUPEKIT_LOG` value. Output: the text of every
    log file the child wrote into its `TROUPEKIT_LOG_DIR`, maybe empty. With
    `named_as` set to `str` or `Path`, that variable is unset and the child
    names the folder with `set_log_dir` instead.
    """
    env = {name: value for name, value in os.environ.items() if name != "TROUPEKIT_LOG"}
    env["TROUPEKIT_LOG_DIR"] = str(tmp_path / "log")
    if variable is not None:
        env["TROUPEKIT_LOG"] = variable
    named = []
    if named_as is not None:
        named = [env.pop("TROUPEKIT_LOG_DIR"), named_as]
    tests = str(pathlib.Path(__file__).parent)
    child = subprocess.run(
        [sys.executable, "-c", LOG_CHILD, tests, kind, calls, LOG_MARKER, *named],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert child.returncode == 0, child.stderr
    assert not (tmp_path / "logs").exists()
    return "".join(path.read_text(encoding="utf-8") for path in (tmp_path / "log").glob("*.jsonl"))


@pytest.mark.parametrize("kind", ["agent", "graph"])
@pytest.mark.parametrize(
    ("calls", "run_logged"),
    [("on", True), ("Info", True), ("Debug", True), ("Warn", False), ("Error", False)],
)
def test_log_level_decides_what_is_written(tmp_path, kind, calls, run_logged):
    """The chosen level decides whether a successful run is logged.

    Input: an agent or graph with one logging call. Output: passes when the
    run's record is there only at `Info` or `Debug`, and no record holds the
    planted prompt although `trace_content` is on.
    """
    log = child_log(tmp_path, kind, calls)
    records = [json.loads(line) for line in log.splitlines()]
    assert (f'{kind}.run"' in log) is run_logged, log
    assert records or not run_logged, log
    assert LOG_MARKER not in log


@pytest.mark.parametrize("kind", ["agent", "graph"])
@pytest.mark.parametrize(
    ("calls", "variable"),
    [("", None), ("off", None), ("Off", None), ("on,off", None), ("Debug", "off")],
)
def test_logging_off_writes_nothing(tmp_path, kind, calls, variable):
    """No call, a switch to off and `TROUPEKIT_LOG=off` all write nothing.

    Input: an agent or graph, its calls and the variable. Output: passes when
    the log folder holds no record.
    """
    assert child_log(tmp_path, kind, calls, variable) == ""


@pytest.mark.parametrize("named_as", ["str", "Path"])
def test_set_log_dir_names_the_folder_of_the_log(tmp_path, named_as):
    """A run writes to the folder `set_log_dir` named, given as either type.

    Input: a `str` or a `pathlib.Path`. Output: passes when the run's record
    is in that folder.
    """
    log = child_log(tmp_path, "agent", "on", named_as=named_as)
    assert 'agent.run"' in log, log


LOG_DIR_REFUSALS = """
import os
import pathlib
import sys

import troupekit

case, first = sys.argv[1], sys.argv[2]


def refused(path):
    try:
        troupekit.set_log_dir(path)
    except troupekit.TroupekitError as error:
        assert error.code == int(troupekit.ErrorCode.InvalidArgument)
        assert "planted-folder" not in error.message + str(error)
        return error.message
    raise AssertionError("the folder was accepted")


if case == "empty":
    assert "empty" in refused("")
elif case == "second":
    troupekit.set_log_dir(first)
    troupekit.set_log_dir(pathlib.Path(first))
    refused(first + "-other")
elif case == "not-utf8":
    assert "UTF-8" in refused(os.fsdecode(os.fsencode(first) + bytes([255])))
else:
    raise AssertionError(case)
print("ran")
"""


@pytest.mark.parametrize("case", ["empty", "second", "not-utf8"])
def test_set_log_dir_refuses_a_wrong_folder(tmp_path, case):
    """An empty, second or non-UTF-8 folder is refused without its path.

    Input: a case name. Output: passes when a child process gets
    `InvalidArgument` and the message does not hold the path.
    """
    hidden = {"TROUPEKIT_LOG", "TROUPEKIT_LOG_DIR"}
    child = subprocess.run(
        [sys.executable, "-c", LOG_DIR_REFUSALS, case, str(tmp_path / "planted-folder")],
        cwd=tmp_path,
        env={name: value for name, value in os.environ.items() if name not in hidden},
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert child.returncode == 0, child.stderr
    assert child.stdout.strip() == "ran"


@pytest.mark.parametrize("builder", [troupekit.AgentBuilder, troupekit.GraphBuilder])
@pytest.mark.parametrize("level", ["info", 3, None])
def test_wrong_log_level_raises_troupekit_error(builder, level):
    """A value that is no `LogLevel` is refused as an invalid argument.

    Input: a builder and a wrong level. Output: passes when `log_level` raises
    `TroupekitError` with code `ErrorCode.InvalidArgument`.
    """
    with pytest.raises(troupekit.TroupekitError) as excinfo:
        builder("wrong").log_level(level)
    assert excinfo.value.code == int(troupekit.ErrorCode.InvalidArgument)
