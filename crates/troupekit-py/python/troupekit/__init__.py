"""Build and run Troupekit agents from Python.
Calls release the GIL while waiting. Use `troupekit.aio` for async calls.
Use `spawn` or `forkserver`, or fork before building an agent or graph
or opening a spend ledger. A forked child that tries to use its parent's
runtime gets `TroupekitError` with code `Unsupported`."""

from troupekit import _troupekit
from troupekit._troupekit import *

__all__ = sorted(name for name in dir(_troupekit) if not name.startswith("_"))
