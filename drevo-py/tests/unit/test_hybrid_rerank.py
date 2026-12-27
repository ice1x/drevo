"""Unit tests for the `rerank` key of `drevo.search.hybrid` and the graph-RAG
procedures from Python (issue #900).

The embedded handle has no reranker installed, so a search without `rerank`
reports a null `rerankScore` and keeps the fused order, and a search asking
for `rerank: true` raises with the setting to configure. The fixture is a
bug tracker: faker-named tickets about a made-up error code.
"""

from __future__ import annotations

import pytest
from faker import Faker

import drevo

_HYBRID = (
    "CALL drevo.search.hybrid($q, 'Ticket', 'embedding', 5, $config) "
    "YIELD node, score, rerankScore "
    "RETURN node.title AS title, score, rerankScore"
)


@pytest.fixture
def code(drevo_db: drevo.Drevo, fake: Faker) -> str:
    """A made-up error code in the titles of two tickets."""
    made_up: str = fake.unique.lexify("err??????").lower()
    drevo_db.execute(
        "CREATE (:Ticket {title: $a, summary: $s1}), (:Ticket {title: $b, summary: $s2})",
        {
            "a": f"{made_up} on {fake.unique.city()}",
            "b": f"{made_up} after {fake.unique.last_name()} deploy",
            "s1": fake.sentence(),
            "s2": fake.sentence(),
        },
    )
    return made_up


def test_without_rerank_the_score_column_is_null(drevo_db: drevo.Drevo, code: str) -> None:
    rows = drevo_db.execute(_HYBRID, {"q": code, "config": {}}).rows
    assert len(rows) == 2
    assert all(r["rerankScore"] is None for r in rows)
    assert rows == drevo_db.execute(_HYBRID, {"q": code, "config": {"rerank": False}}).rows


def test_rerank_without_a_reranker_names_the_setting(drevo_db: drevo.Drevo, code: str) -> None:
    with pytest.raises(drevo.CypherError, match="DREVO_RERANK_MODEL_DIR"):
        drevo_db.execute(_HYBRID, {"q": code, "config": {"rerank": True}})


def test_a_bad_rerank_value_raises(drevo_db: drevo.Drevo, code: str) -> None:
    with pytest.raises(drevo.CypherError, match="rerank.top must be a positive integer"):
        drevo_db.execute(_HYBRID, {"q": code, "config": {"rerank": {"top": 0}}})


def test_rag_retrieve_passes_rerank_to_the_search(drevo_db: drevo.Drevo, code: str) -> None:
    with pytest.raises(drevo.CypherError, match="DREVO_RERANK_MODEL_DIR"):
        drevo_db.execute(
            "CALL drevo.rag.retrieve($q, {label: 'Ticket', rerank: true}) YIELD node RETURN node",
            {"q": code},
        )
