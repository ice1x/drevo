"""Unit tests for `drevo.semantic.info` from Python (issues #267, #901).

The embedded handle has no server-side embedder: neither an upstream nor a
local model. `semantic.info` still answers one row, with every column but
`embedder_present` null, including the `backend` column added for the local
embedder. Registering an auto target on that handle stores nothing new: a
written note keeps no `embedding` property.
"""

from __future__ import annotations

from faker import Faker

import drevo

_INFO = (
    "CALL drevo.semantic.info() "
    "YIELD embedder_present, model, dimension, upstream, backend "
    "RETURN embedder_present, model, dimension, upstream, backend"
)


def test_info_reports_no_embedder_and_no_backend(drevo_db: drevo.Drevo) -> None:
    rows = drevo_db.execute(_INFO).rows
    assert rows == [
        {
            "embedder_present": False,
            "model": None,
            "dimension": None,
            "upstream": None,
            "backend": None,
        }
    ]


def test_without_an_embedder_a_write_is_not_embedded(drevo_db: drevo.Drevo, fake: Faker) -> None:
    drevo_db.execute("CALL drevo.semantic.register('Note', 'text', 'embedding', 'auto')")
    title = fake.unique.catch_phrase()
    drevo_db.execute(
        "CREATE (:Note {title: $title, text: $text})",
        {"title": title, "text": fake.paragraph()},
    )
    rows = drevo_db.execute(
        "MATCH (n:Note {title: $title}) RETURN n.embedding IS NULL AS missing",
        {"title": title},
    ).rows
    assert rows == [{"missing": True}]
