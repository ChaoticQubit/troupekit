"""Async forms of the troupekit handles, for asyncio code.

Same names as `troupekit`; every blocking call runs in `asyncio.to_thread`,
so the event loop keeps running. Input: none. Output: the wrapper classes.
"""

import asyncio

from troupekit import _troupekit


async def _until_cancelled(call, *args):
    """Runs a blocking native call on a thread; a cancelled awaiting task,
    as `asyncio.wait_for` cancels it on a timeout, stops the run after its
    step in flight, which is billed.

    Input: the native method and its arguments. Output: its value;
    re-raises `CancelledError` after setting the call's stop flag.
    """
    cancel = _troupekit._Cancel()
    try:
        return await asyncio.to_thread(call, *args, _cancel=cancel)
    except asyncio.CancelledError:
        cancel.set()
        raise


def _native(builder):
    """Unwraps an async builder to its native one.

    Input: an agent builder of either module. Output: the native builder.
    """
    return builder._inner if isinstance(builder, AgentBuilder) else builder


class AgentBuilder:
    """Async-building form of `troupekit.AgentBuilder`.

    Input: an agent name, or `_inner`, a native builder to wrap. Output: a
    builder whose setters return wrapped builders and whose `build` is async.
    """

    def __init__(self, name=None, *, _inner=None):
        if (name is None) == (_inner is None):
            raise TypeError("pass exactly one of name or _inner")
        self._inner = _inner if _inner is not None else _troupekit.AgentBuilder(name)

    @staticmethod
    def from_toml(text):
        """Loads a persona TOML text. Input: the text. Output: a wrapped builder.

        The text is validated by `build`, as in the native builder.
        """
        return AgentBuilder(_inner=_troupekit.AgentBuilder.from_toml(text))

    @staticmethod
    def from_toml_file(path):
        """Loads a persona TOML file. Input: the path. Output: a wrapped builder.

        The file is read and validated by `build`, as in the native builder.
        """
        return AgentBuilder(_inner=_troupekit.AgentBuilder.from_toml_file(path))

    def __getattr__(self, name):
        """Forwards a setter and wraps the builder it returns.

        Input: a setter name of the native builder. Output: a function that
        calls it with the same arguments and returns a wrapped builder.
        """
        setter = getattr(self._inner, name)

        def call(*args, **kwargs):
            """Calls the native setter.

            Input: its arguments. Output: a wrapped builder.
            """
            return AgentBuilder(_inner=setter(*args, **kwargs))

        return call

    def agent_tool(self, member):
        """Adds one member as a tool. Input: an agent builder of either
        module. Output: a wrapped builder.
        """
        return AgentBuilder(_inner=self._inner.agent_tool(_native(member)))

    def delegates(self, coworkers):
        """Adds coworkers behind `delegate_work`. Input: agent builders of
        either module. Output: a wrapped builder.
        """
        return AgentBuilder(_inner=self._inner.delegates([_native(c) for c in coworkers]))

    def members(self, members, mode):
        """Makes this agent a team leader. Input: agent builders of either
        module and a `TeamMode`. Output: a wrapped builder.
        """
        return AgentBuilder(_inner=self._inner.members([_native(m) for m in members], mode))

    def manages(self, members):
        """Makes this agent a crew manager. Input: agent builders of either
        module. Output: a wrapped builder.
        """
        return AgentBuilder(_inner=self._inner.manages([_native(m) for m in members]))

    def handoffs(self, agents):
        """Lets this agent hand a request on. Input: agent builders of
        either module. Output: a wrapped builder.
        """
        return AgentBuilder(_inner=self._inner.handoffs([_native(a) for a in agents]))

    async def build(self):
        """Builds the agent off the event loop.

        Input: none. Output: an `AgentHandle`; raises `TroupekitError`.
        """
        return AgentHandle(await asyncio.to_thread(self._inner.build))


class AgentHandle:
    """Async form of `troupekit.AgentHandle`.

    Input: the native handle. Output: async `run`, `run_outcome`, `start`,
    `resume`, `resume_for`, `history`, `fork`, `continue_from`, and `stream`
    returning an async `RunStream`.
    """

    def __init__(self, inner):
        self._inner = inner

    async def run(self, input):
        """Runs the agent; cancelling the awaiting task cancels the run.

        Input: the user text. Output: the answer text.
        """
        return (await self.run_outcome(input)).text

    async def run_outcome(self, input):
        """Runs the agent as a stream, so cancelling the awaiting task, as
        `asyncio.wait_for` does on a timeout, cancels the run after its step
        in flight, which is billed.

        Input: the user text. Output: a `RunResult`.
        """
        stream = await self.stream(input)
        return await stream.result()

    async def start(self, input):
        """Starts a run without a model call.

        Input: the text. Output: the run id.
        """
        return await asyncio.to_thread(self._inner.start, input)

    async def resume(self, run_id):
        """Resumes a run to its end; cancelling the awaiting task stops it.

        Input: the run id. Output: the answer text.
        """
        return await _until_cancelled(self._inner.resume, run_id)

    async def resume_for(self, run_id, budget_ms):
        """Resumes a run for one window; cancelling the awaiting task stops it.

        Input: run id, budget. Output: a `Progress`.
        """
        return await _until_cancelled(self._inner.resume_for, run_id, budget_ms)

    async def history(self, run_id):
        """Lists a run's kept checkpoints.

        Input: the run id. Output: a list of `Checkpoint`.
        """
        return await asyncio.to_thread(self._inner.history, run_id)

    async def fork(self, run_id, step):
        """Forks a run at a kept step.

        Input: run id, step. Output: the new run id.
        """
        return await asyncio.to_thread(self._inner.fork, run_id, step)

    async def continue_from(self, run_id, message_index, input):
        """Continues a run from one of its messages as a new run;
        cancelling the awaiting task stops the new run.

        Input: run id, message index, text. Output: a `RunResult`.
        """
        return await _until_cancelled(self._inner.continue_from, run_id, message_index, input)

    async def stream(self, input):
        """Starts a streamed run once its run id is known.

        Input: the user text. Output: an async `RunStream`; a setup error
        raises `TroupekitError` here, as `start` does.
        """
        return RunStream(await asyncio.to_thread(self._inner.stream, input))


class GraphBuilder:
    """Async-building form of `troupekit.GraphBuilder`.

    Input: a graph name, or `_inner`, a native builder to wrap. Output: a
    builder whose setters return wrapped builders and whose `build` is async.
    """

    def __init__(self, name=None, *, _inner=None):
        if (name is None) == (_inner is None):
            raise TypeError("pass exactly one of name or _inner")
        self._inner = _inner if _inner is not None else _troupekit.GraphBuilder(name)

    def agent(self, id, agent):
        """Adds an agent node. Input: the node id and an agent builder of
        either module. Output: a wrapped builder.
        """
        return GraphBuilder(_inner=self._inner.agent(id, _native(agent)))

    def __getattr__(self, name):
        """Forwards a setter and wraps the builder it returns.

        Input: a setter name of the native builder. Output: a function that
        calls it with the same arguments and returns a wrapped builder.
        """
        setter = getattr(self._inner, name)

        def call(*args, **kwargs):
            """Calls the native setter.

            Input: its arguments. Output: a wrapped builder.
            """
            return GraphBuilder(_inner=setter(*args, **kwargs))

        return call

    async def build(self):
        """Builds the graph off the event loop.

        Input: none. Output: a `GraphHandle`; raises `TroupekitError`.
        """
        return GraphHandle(await asyncio.to_thread(self._inner.build))


class GraphHandle:
    """Async form of `troupekit.GraphHandle`.

    Input: the native handle. Output: async `run`, `run_result`, `start`,
    `resume`, `resume_for`, `history`, `fork`, `forks`, `replay_from`,
    `answer`, `update_state`, and `stream` returning an async `RunStream`.
    """

    def __init__(self, inner):
        self._inner = inner

    async def run(self, input):
        """Runs the graph; cancelling the awaiting task stops the run.

        Input: the input text. Output: the output text.
        """
        return await _until_cancelled(self._inner.run, input)

    async def run_result(self, input):
        """Runs the graph; cancelling the awaiting task stops the run.

        Input: the input text. Output: a `GraphResult`.
        """
        return await _until_cancelled(self._inner.run_result, input)

    async def start(self, input):
        """Starts a run without running a step.

        Input: the text. Output: the run id.
        """
        return await asyncio.to_thread(self._inner.start, input)

    async def resume(self, run_id):
        """Resumes a run to its end; cancelling the awaiting task stops it.

        Input: the run id. Output: the output text.
        """
        return await _until_cancelled(self._inner.resume, run_id)

    async def resume_for(self, run_id, budget_ms):
        """Resumes a run for one window; cancelling the awaiting task stops it.

        Input: run id, budget. Output: a `Progress`.
        """
        return await _until_cancelled(self._inner.resume_for, run_id, budget_ms)

    async def history(self, run_id):
        """Lists a graph run's kept checkpoints.

        Input: the run id. Output: a list of `Checkpoint`.
        """
        return await asyncio.to_thread(self._inner.history, run_id)

    async def fork(self, run_id, step):
        """Forks a graph run at a kept step.

        Input: run id, step. Output: the new run id.
        """
        return await asyncio.to_thread(self._inner.fork, run_id, step)

    async def forks(self, run_id):
        """Lists the runs forked from a graph run.

        Input: the run id. Output: a list of `ForkLink`.
        """
        return await asyncio.to_thread(self._inner.forks, run_id)

    async def replay_from(self, run_id, node):
        """Forks a graph run just before a node first ran.

        Input: run id, node id. Output: the new run id.
        """
        return await asyncio.to_thread(self._inner.replay_from, run_id, node)

    async def answer(self, run_id, node, value_json):
        """Answers a paused human node and continues the run; cancelling
        the awaiting task stops the run.

        Input: run id, node id, JSON text. Output: the output text.
        """
        return await _until_cancelled(self._inner.answer, run_id, node, value_json)

    async def update_state(self, run_id, node, value_json):
        """Sets a node's output in a graph run.

        Input: run id, node id, JSON text. Output: None.
        """
        return await asyncio.to_thread(self._inner.update_state, run_id, node, value_json)

    async def stream(self, input):
        """Starts a streamed graph run once its run id is known.

        Input: the input text. Output: an async `RunStream`; a setup error
        raises `TroupekitError` here, as `start` does.
        """
        return RunStream(await asyncio.to_thread(self._inner.stream, input))


class RunStream:
    """Async form of `troupekit.RunStream`, also an async iterator.

    Input: the native stream. Output: `async for event in stream` yields each
    event; `next` and `result` are async, the rest forward unchanged.
    """

    def __init__(self, inner):
        self._inner = inner

    def __aiter__(self):
        """Returns the stream itself.

        Input: none. Output: this stream.
        """
        return self

    async def __anext__(self):
        """Waits for the next event. Input: none. Output: the event.

        Raises StopAsyncIteration when the stream has ended.
        """
        event = await self.next()
        if event is None:
            raise StopAsyncIteration
        return event

    async def next(self):
        """Waits for the next event.

        Input: none. Output: an `Event` or None at the end.
        """
        return await self._until_cancelled(self._inner.next)

    async def result(self):
        """Waits for the run to end.

        Input: none. Output: its `RunResult`.
        """
        return await self._until_cancelled(self._inner.result)

    async def _until_cancelled(self, call):
        """Runs `call` on a thread; a cancelled awaiting task cancels the run.

        Input: the blocking stream method. Output: its value; re-raises
        `CancelledError` after asking the run to stop.
        """
        try:
            return await asyncio.to_thread(call)
        except asyncio.CancelledError:
            self._inner.cancel()
            raise

    def set_listener(self, listener):
        """Pushes events to `listener.on_event`.

        Input: the listener. Output: None.
        """
        return self._inner.set_listener(listener)

    def cancel(self):
        """Cancels the run; its checkpoint is kept.

        Input: none. Output: None.
        """
        return self._inner.cancel()

    def run_id(self):
        """Returns the run id.

        Input: none. Output: the id text.
        """
        return self._inner.run_id()

    def dropped_deltas(self):
        """Returns how many text deltas a full buffer dropped.

        Output: an int.
        """
        return self._inner.dropped_deltas()
