import types
from collections.abc import Iterable, Mapping, Sequence
from os import PathLike
from typing import Any, ClassVar, Literal, Protocol, TypeAlias, overload

from typing_extensions import Self

class _Numeric(Protocol):
    """Matches numeric numpy scalars without importing numpy."""
    def __int__(self) -> int: ...
    def __float__(self) -> float: ...

class _NpDType(Protocol):
    """Matches numpy dtype objects without importing numpy."""
    kind: str

class TauLoader(Protocol):
    """Ingestion loader protocol for `Lens.load`.

    Implement `__tau_batches__` to yield one batch per layer. Each batch
    may be any source `Lens.load` accepts: triples, a frame-like object,
    a dict of columns, a structured array, or a nested loader.
    """

    def __tau_batches__(self) -> Iterable[Any]: ...

class _FrameLike(Protocol):
    """Frame-like source for `Lens.load`: named columns by item access."""

    columns: Sequence[str]
    def __getitem__(self, key: str, /) -> Any: ...

LoadSource: TypeAlias = (
    str
    | PathLike[str]
    | TauLoader
    | _FrameLike
    | Mapping[str, Any]
    | Iterable[tuple[int, int, Scalar]]
    # Structured arrays and other duck-typed sources load at runtime too.
    | Any
)

Scalar: TypeAlias = int | float | str | bool | None | _Numeric
DTypeLike: TypeAlias = DType | type | str | _NpDType
AggName: TypeAlias = Literal["min", "max", "avg", "sum", "count"]

class DType:
    """Declared value type of a base lens.

    Anywhere a dtype is accepted, the builtin types `int`, `float`, `str` and
    `bool`, their names, and numpy dtypes work too.
    """
    INT: ClassVar[DType]
    FLOAT: ClassVar[DType]
    STR: ClassVar[DType]
    BOOL: ClassVar[DType]
    @property
    def name(self) -> str: ...

class TauError(Exception):
    """A statement error raised by the engine."""

class LayerInfo:
    id: int
    written_at: int
    min_start: int
    max_end: int
    tau_count: int

LensKind: TypeAlias = Literal["base", "derived", "materialised"]

class LensInfo:
    """Summary of one lens returned by `Lens.info`.

    `stats` is a dict dynamic on the dtype of the values: numeric stats
    carry count, missing, non_finite, min, max, mean, stddev and p25/p50/p75;
    str stats carry count, missing, distinct, most_frequent ([value, count]
    or None) and min_len/max_len/mean_len; bool stats carry count, missing,
    true_count, false_count and true_fraction; mixed stats carry per-type
    counts. `stats` is None for multi-axis lenses.
    """

    name: str
    kind: LensKind
    dtype: str | None
    axes: list[str]
    ttl_secs: int | None
    as_of: int | None
    layers: int
    stored_taus: int
    first_written_at: int | None
    last_written_at: int | None
    valid_from: int | None
    valid_to: int | None
    segments: int
    covered: int
    null_segments: int
    stats: dict[str, Any] | None

class DatabaseInfo:
    """Summary of one database returned by `Tau.info`."""

    name: str
    active: bool
    lenses: list[LensInfo]

class Expr:
    """A composable temporal expression."""
    def and_(self, other: Any) -> Expr: ...
    def or_(self, other: Any) -> Expr: ...
    def __add__(self, other: Any) -> Expr: ...
    def __radd__(self, other: Any) -> Expr: ...
    def __sub__(self, other: Any) -> Expr: ...
    def __rsub__(self, other: Any) -> Expr: ...
    def __mul__(self, other: Any) -> Expr: ...
    def __rmul__(self, other: Any) -> Expr: ...
    def __truediv__(self, other: Any) -> Expr: ...
    def __rtruediv__(self, other: Any) -> Expr: ...
    def __mod__(self, other: Any) -> Expr: ...
    def __rmod__(self, other: Any) -> Expr: ...
    def __and__(self, other: Any) -> Expr: ...
    def __or__(self, other: Any) -> Expr: ...
    def __eq__(self, other: object) -> Expr: ...  # type: ignore[override]
    def __ne__(self, other: object) -> Expr: ...  # type: ignore[override]
    def __lt__(self, other: Any) -> Expr: ...
    def __le__(self, other: Any) -> Expr: ...
    def __gt__(self, other: Any) -> Expr: ...
    def __ge__(self, other: Any) -> Expr: ...
    def __neg__(self) -> Expr: ...
    def __invert__(self) -> Expr: ...

class Lens:
    """A named handle to one lens of an engine.

    The handle is bound to the database that was active when it was created.
    Every operation targets that database, even after `use_database`.
    """
    @property
    def name(self) -> str: ...
    @overload
    def __getitem__(self, key: int) -> Scalar: ...
    @overload
    def __getitem__(self, key: slice) -> list[tuple[int, int, Scalar]]: ...
    # `lens[a:b]` is `lens.range(a, b)`. A missing bound means the full time
    # axis (start defaults to i64::MIN, stop to i64::MAX). A step other than
    # None or 1 raises TypeError.
    def expr(self) -> Expr: ...
    def append(self, start: int, end: int, value: Scalar) -> None: ...
    def append_batch(self, taus: Sequence[tuple[int, int, Scalar]]) -> None: ...
    def append_array(
        self,
        start: Sequence[int],
        end: Sequence[int],
        values: Sequence[Scalar],
    ) -> None:
        """Append parallel arrays of starts, ends and values as one layer.

        Accepts numpy arrays, pandas Series or plain sequences, converted
        through `tolist()` when available. Lengths must be equal.
        """
    def append_frame(
        self,
        frame: Any,
        *,
        start: str = ...,
        end: str = ...,
        value: str = ...,
    ) -> None:
        """Append a dataframe with start, end and value columns as one layer.

        A pandas DataFrame works without pandas being imported: columns are
        read through `__getitem__` and `tolist()`.
        """
    def load(
        self,
        source: LoadSource,
        *,
        start: str = ...,
        end: str = ...,
        value: str = ...,
    ) -> int:
        """Load any supported source as new layers. Returns the row count.

        Accepted sources: a CSV path in `copy_csv` format, a frame-like
        object or dict with `start`, `end` and `value` columns (names
        configurable via the keyword arguments), a structured array with
        those fields, an iterable of `(start, end, value)` triples, or a
        `TauLoader` whose `__tau_batches__()` yields batches. Each batch
        loads as one layer.
        """
    def append_nd(self, taus: Sequence[tuple[Sequence[tuple[int, int]], Scalar]]) -> None: ...
    def copy_csv(self, path: str) -> None: ...
    def at(self, t: int, *, as_of: int | None = ..., layer_id: int | None = ...) -> Scalar:
        """Point lookup at valid time `t`.

        `as_of` queries the past state at a transaction time, `layer_id` pins
        one layer. They are mutually exclusive: passing both raises TypeError.

        Both forms work on base, materialised and lazy derived lenses
        (`layer_id` only where layers exist: base and materialised).
        A pinned `as_of` lookup bypasses TTL at every level.
        """
    def at_nd(
        self, coords: Sequence[int], *, as_of: int | None = ..., layer_id: int | None = ...
    ) -> Scalar:
        """N-dimensional point lookup.

        `as_of` pins the lookup to a transaction time and bypasses TTL;
        `layer_id` pins one layer. They are mutually exclusive.
        """
    def range(
        self,
        start: int,
        end: int,
        *,
        where: Any | None = ...,
        limit: int | None = ...,
        offset: int | None = ...,
        as_of: int | None = ...,
    ) -> list[tuple[int, int, Scalar]]: ...
    def range_nd(
        self, start: int, end: int, fixed: Sequence[int], *, as_of: int | None = ...
    ) -> list[tuple[int, int, Scalar]]: ...
    def to_numpy(
        self, start: int | None = ..., end: int | None = ..., *, as_of: int | None = ...
    ) -> Any:
        """Segments as a numpy structured array with start, end and value fields.

        Bounds default to the full time axis. Requires numpy, imported lazily.
        """
    def to_frame(
        self, start: int | None = ..., end: int | None = ..., *, as_of: int | None = ...
    ) -> Any:
        """Segments as a pandas DataFrame with start, end and value columns.

        Bounds default to the full time axis. Requires pandas, imported lazily.
        """
    def to_step(
        self, start: int | None = ..., end: int | None = ..., *, as_of: int | None = ...
    ) -> tuple[list[int], list[Any]]:
        """`(x, y)` points for `Axes.step(x, y, where="post")`.

        Gaps between segments become NaN so the line breaks. No plotting or
        array library is imported.
        """
    def reduce(self, start: int, end: int, func: AggName, *, as_of: int | None = ...) -> Scalar: ...
    def min(self, start: int, end: int, *, as_of: int | None = ...) -> Scalar: ...
    def max(self, start: int, end: int, *, as_of: int | None = ...) -> Scalar: ...
    def avg(self, start: int, end: int, *, as_of: int | None = ...) -> Scalar: ...
    def sum(self, start: int, end: int, *, as_of: int | None = ...) -> Scalar: ...
    def count(self, start: int, end: int, *, as_of: int | None = ...) -> Scalar: ...
    def min_over(self, rel_start: int, rel_end: int) -> Expr: ...
    def max_over(self, rel_start: int, rel_end: int) -> Expr: ...
    def avg_over(self, rel_start: int, rel_end: int) -> Expr: ...
    def sum_over(self, rel_start: int, rel_end: int) -> Expr: ...
    def count_over(self, rel_start: int, rel_end: int) -> Expr: ...
    def history(self, range: tuple[int, int] | None = ...) -> list[LayerInfo]:
        """Layer metadata for base and materialised lenses.

        Lazy derived lenses store no layers; calling this on one raises
        `TauError`.
        """
    def info(self, *, as_of: int | None = ...) -> LensInfo:
        """Summary info: schema, storage counts and dtype-dynamic stats.

        Stats are computed over the resolved segments, per segment like a
        `describe()` of `to_frame()`. Live info applies TTL; `as_of` pins
        the view and bypasses TTL. Multi-axis lenses report storage facts
        only (`stats` is None).
        """
    def describe(self, *, as_of: int | None = ...) -> LensInfo:
        """Alias of `info`, matching the pandas `describe` name."""
    def set_ttl(self, secs: int) -> None: ...
    def unset_ttl(self) -> None: ...
    def set_compact(self, threshold: int) -> None: ...
    def unset_compact(self) -> None: ...
    def drop(self) -> None: ...
    def __add__(self, other: Any) -> Expr: ...
    def __radd__(self, other: Any) -> Expr: ...
    def __sub__(self, other: Any) -> Expr: ...
    def __rsub__(self, other: Any) -> Expr: ...
    def __mul__(self, other: Any) -> Expr: ...
    def __rmul__(self, other: Any) -> Expr: ...
    def __truediv__(self, other: Any) -> Expr: ...
    def __rtruediv__(self, other: Any) -> Expr: ...
    def __mod__(self, other: Any) -> Expr: ...
    def __rmod__(self, other: Any) -> Expr: ...
    def __and__(self, other: Any) -> Expr: ...
    def __or__(self, other: Any) -> Expr: ...
    def __eq__(self, other: object) -> Expr: ...  # type: ignore[override]
    def __ne__(self, other: object) -> Expr: ...  # type: ignore[override]
    def __lt__(self, other: Any) -> Expr: ...
    def __le__(self, other: Any) -> Expr: ...
    def __gt__(self, other: Any) -> Expr: ...
    def __ge__(self, other: Any) -> Expr: ...
    def __neg__(self) -> Expr: ...
    def __invert__(self) -> Expr: ...

class Transaction:
    """Context manager: commits on success, rolls back on an exception."""
    def __enter__(self) -> None: ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: types.TracebackType | None,
    ) -> bool: ...

class Tau:
    """In-memory, WAL-backed or disk-backed Tau engine."""
    def __init__(self, compact_threshold: int = 8) -> None: ...
    @staticmethod
    def open_wal(path: str, compact_threshold: int = 8) -> Tau: ...
    @staticmethod
    def open_wal_signed(
        path: str, key_path: str | None = None, compact_threshold: int = 8
    ) -> Tau: ...
    @staticmethod
    def open_wal_verifying(
        path: str, compact_threshold: int = 8
    ) -> Tau: ...
    @staticmethod
    def generate_signing_key(key_path: str) -> str: ...
    @staticmethod
    def open_disk(
        dir: str,
        compact_threshold: int = 8,
        wal_fsync_each: bool = True,
        wal_max_bytes: int | None = None,
    ) -> Tau: ...
    def __enter__(self) -> Self: ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: types.TracebackType | None,
    ) -> bool: ...
    def __getitem__(self, name: str) -> Lens: ...
    @property
    def active(self) -> str | None: ...
    @property
    def databases(self) -> list[str]: ...
    @property
    def lenses(self) -> list[str]: ...
    @property
    def is_in_transaction(self) -> bool: ...
    def create_database(self, name: str) -> None: ...
    def drop_database(self, name: str) -> None: ...
    def use_database(self, name: str) -> None: ...
    def info(self) -> list[DatabaseInfo]:
        """Summary info for every database, sorted by name."""
    def database_info(self, name: str) -> DatabaseInfo:
        """Summary info for the named database, active or not."""
    def lens(self, name: str) -> Lens: ...
    def create_lens(self, name: str, dtype: DTypeLike) -> Lens: ...
    def create_lens_nd(self, name: str, dtype: DTypeLike, axes: Sequence[str]) -> Lens: ...
    def derive(
        self, name: str, expr: Any, range: tuple[int, int] | None = ...
    ) -> Lens: ...
    def xderive(
        self, name: str, expr: Any, range: tuple[int, int] | None = ...
    ) -> Lens: ...
    def backup(self, db_name: str, path: str) -> None: ...
    def restore(self, db_name: str, path: str) -> None: ...
    def begin(self) -> None: ...
    def commit(self) -> None: ...
    def rollback(self) -> None: ...
    def transaction(self) -> Transaction: ...
    def set_fixed_clock_ms(self, ms: int | None = ...) -> None: ...
    def now_ms(self) -> int: ...
    def arm_wal_write_failure(self, nth: int) -> None: ...
    def disarm_faults(self) -> None: ...
    def set_wal_fsync_each(self, on: bool) -> None: ...
    def set_wal_max_bytes(self, bytes: int) -> None: ...
    def flush_wal(self) -> None: ...
