"""WinGet-exact version ordering.

Implements the algorithm documented in ``winget-pkgs/doc/Authoring.md``
("Version Sorting in WinGet"):

1. If there is a digit before the first ``.`` (or there is no ``.``), strip
   leading non-digit characters (``v1.0.1`` -> ``1.0.1``).
2. Split on ``.``.
3. Each section becomes a ``Part``: leading digits are the integer, the
   remainder is the string (``2024Mar15`` -> ``2024`` + ``Mar15``).
4. Compare parts in order; pad the shorter version with ``Part(0, "")``.
5. Within a part: larger integer wins; if equal, the part with *no* string
   is greater (``34`` > ``34-beta``); if both have strings, compare
   case-insensitively.

This differs from the old ad-hoc comparison in ``unified_utils``, which
dropped every non-numeric component and therefore treated ``1.2.3-beta`` as
equal to ``1.2.3``.
"""

from __future__ import annotations

import re
from functools import cmp_to_key
from typing import Iterable, List, Optional

_LEADING_DIGITS = re.compile(r"\d+")


class Part:
    """One dot-separated section of a version, split into integer + string."""

    __slots__ = ("integer", "string")

    def __init__(self, integer: int = 0, string: str = "") -> None:
        self.integer = integer
        self.string = string

    def __repr__(self) -> str:  # pragma: no cover - debugging aid
        return f"Part({self.integer!r}, {self.string!r})"


def _strip_preamble(version: str) -> str:
    text = version.strip()
    if not text:
        return text

    first_dot = text.find(".")
    prefix = text if first_dot == -1 else text[:first_dot]
    if not any(char.isdigit() for char in prefix):
        # No digit before the first '.', so the preamble rule does not apply.
        return text

    index = 0
    while index < len(text) and not text[index].isdigit():
        index += 1
    return text[index:]


def _make_part(section: str) -> Part:
    text = section.strip()
    match = _LEADING_DIGITS.match(text)
    if not match:
        return Part(0, text)
    return Part(int(match.group()), text[match.end():])


def _compare_parts(left: Part, right: Part) -> int:
    if left.integer != right.integer:
        return -1 if left.integer < right.integer else 1

    left_string, right_string = left.string, right.string
    if not left_string and not right_string:
        return 0
    # An empty string component outranks a non-empty one (1.2.34 > 1.2.34-beta).
    if not left_string:
        return 1
    if not right_string:
        return -1

    left_folded, right_folded = left_string.casefold(), right_string.casefold()
    if left_folded == right_folded:
        return 0
    return -1 if left_folded < right_folded else 1


def compare_versions(left: Optional[str], right: Optional[str]) -> int:
    """Compare two version strings the way WinGet does.

    Returns -1 if ``left`` sorts lower, 0 if they are equivalent, 1 if
    ``left`` sorts higher.
    """

    left_parts = [_make_part(section) for section in _strip_preamble(left or "").split(".")]
    right_parts = [_make_part(section) for section in _strip_preamble(right or "").split(".")]

    empty_part = Part(0, "")
    for index in range(max(len(left_parts), len(right_parts))):
        left_part = left_parts[index] if index < len(left_parts) else empty_part
        right_part = right_parts[index] if index < len(right_parts) else empty_part
        result = _compare_parts(left_part, right_part)
        if result:
            return result
    return 0


def is_newer(upstream: Optional[str], current: Optional[str]) -> bool:
    """True when ``upstream`` is strictly newer than ``current``."""

    if not upstream:
        return False
    return compare_versions(upstream, current) > 0


def versions_equal(left: Optional[str], right: Optional[str]) -> bool:
    return compare_versions(left, right) == 0


def max_version(versions: Iterable[str]) -> Optional[str]:
    """Return the highest version using WinGet ordering, or None if empty."""

    best: Optional[str] = None
    for version in versions:
        if not version:
            continue
        if best is None or compare_versions(version, best) > 0:
            best = version
    return best


def sorted_versions(versions: Iterable[str], reverse: bool = True) -> List[str]:
    return sorted((v for v in versions if v), key=cmp_to_key(compare_versions), reverse=reverse)
