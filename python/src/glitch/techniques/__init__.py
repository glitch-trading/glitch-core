from array import array
from collections.abc import Callable
from types import MappingProxyType

from ._inputs import Batch as Batch
from .breakout import targets as breakout_targets
from .funding import targets as funding_targets

TECHNIQUES: MappingProxyType[str, Callable[[Batch, None], array[int]]] = MappingProxyType(
    {"breakout_24_12": breakout_targets, "funding_carry_24": funding_targets}
)
