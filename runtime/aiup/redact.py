"""Hide secrets in log text before aiup saves or shows it.

``redact`` replaces the parts of a line that look like credentials with
``***``: the user and password in a URL (``https://user:pass@host`` becomes
``https://***@host``), the value of an ``Authorization`` header, and common
token shapes (GitHub, GitLab, OpenAI-style ``sk-`` keys, npm, Slack and AWS
access key IDs). Each pattern needs a fixed prefix and a long run of token
characters, so version numbers and paths stay as they are.

macos/aiup has the same rules as sed expressions (``FLEET_REDACT_SED``); keep
them in step.
"""

from __future__ import annotations

import re

MASK = "***"

# scheme://userinfo@ -> scheme://***@. Userinfo stops at whitespace, "/", "?",
# "#" and "@", so a path or query with an "@" in it is left alone.
_URL_USERINFO = re.compile(r"\b([A-Za-z][A-Za-z0-9+.-]{0,31}://)[^\s/?#@]+@")

# Authorization: VALUE (also "authorization=", or a quoted JSON key) -> the
# rest of the line is hidden, so "Bearer", "Basic" and the like go too.
_AUTHORIZATION = re.compile(r"(?i)\b(authorization[\"']?\s*[:=]\s*)\S[^\r\n]*")

# Token shapes. Each must start where no other token character comes first.
_TOKENS = re.compile(
    r"(?<![A-Za-z0-9_])(?:"
    r"gh[pousr]_[A-Za-z0-9]{20,}"               # GitHub tokens (ghp_, gho_, ghs_, ghu_, ghr_)
    r"|github_pat_[A-Za-z0-9_]{20,}"            # GitHub fine-grained tokens
    r"|glpat-[A-Za-z0-9_-]{20,}"                # GitLab personal tokens
    r"|xox[abpr]-[A-Za-z0-9-]{10,}"             # Slack tokens
    r"|npm_[A-Za-z0-9]{36}(?![A-Za-z0-9])"      # npm tokens
    r"|AKIA[0-9A-Z]{16}(?![A-Za-z0-9])"         # AWS access key IDs
    r")"
    # sk- keys need 20+ token characters with at least one digit, and may not
    # follow "/", "." or "-", so names like my-sk-tool-... and paths stay.
    r"|(?<![A-Za-z0-9_./-])sk-(?=[A-Za-z0-9_-]*[0-9])[A-Za-z0-9_-]{20,}"
)

# Cheap test before the regexes run: every match holds one of these (lowercase).
_HINTS = ("://", "authorization", "ghp_", "gho_", "ghs_", "ghu_", "ghr_", "github_pat_", "glpat-",
          "xox", "npm_", "akia", "sk-")


def redact(text: str) -> str:
    """The text with URL passwords, Authorization values and tokens shown as ***."""
    lowered = text.lower()
    if not any(hint in lowered for hint in _HINTS):
        return text
    text = _URL_USERINFO.sub(r"\1" + MASK + "@", text)
    text = _AUTHORIZATION.sub(r"\1" + MASK, text)
    return _TOKENS.sub(MASK, text)
