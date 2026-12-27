"""Unit tests for node similarity and link prediction from Python:
`drevo.similarity.neighbours`, `drevo.linkprediction.score` and
`drevo.linkprediction.top`, through the Cypher API.

The fixture is a bug tracker: faker-named engineers who work on components,
two of them on the same two components and one on a third.
"""

from __future__ import annotations

import math

import pytest
from faker import Faker

import drevo


@pytest.fixture
def tracker(drevo_db: drevo.Drevo, fake: Faker) -> list[str]:
    """Three engineers; the first two share two components, the third works alone."""
    names = [fake.unique.first_name() for _ in range(3)]
    drevo_db.execute(
        "CREATE (a:Engineer {name: $a}), (b:Engineer {name: $b}), (c:Engineer {name: $c}), "
        "(api:Component {name: 'api'}), (db:Component {name: 'db'}), "
        "(ui:Component {name: 'ui'}), "
        "(a)-[:WORKS_ON]->(api), (a)-[:WORKS_ON]->(db), "
        "(b)-[:WORKS_ON]->(api), (b)-[:WORKS_ON]->(db), (c)-[:WORKS_ON]->(ui)",
        {"a": names[0], "b": names[1], "c": names[2]},
    )
    return names


def test_engineers_on_the_same_components_are_alike(
    drevo_db: drevo.Drevo, tracker: list[str]
) -> None:
    rows = drevo_db.execute(
        "CALL drevo.similarity.neighbours({labels: ['Engineer']}) "
        "YIELD node1, node2, similarity "
        "RETURN node1.name AS a, node2.name AS b, similarity"
    ).rows
    assert rows == [
        {"a": tracker[0], "b": tracker[1], "similarity": 1.0},
        {"a": tracker[1], "b": tracker[0], "similarity": 1.0},
    ]


def test_link_scores_by_hand(drevo_db: drevo.Drevo, tracker: list[str]) -> None:
    query = (
        "MATCH (a:Engineer {name: $a}), (b:Engineer {name: $b}) "
        "CALL drevo.linkprediction.score(a, b, {metric: $metric}) YIELD score RETURN score"
    )

    def score(metric: str) -> float:
        rows = drevo_db.execute(query, {"a": tracker[0], "b": tracker[1], "metric": metric})
        return float(rows.rows[0]["score"])

    assert score("commonNeighbours") == 2.0
    # api and db each have two engineers.
    assert score("adamicAdar") == pytest.approx(2 / math.log(2))
    assert score("resourceAllocation") == pytest.approx(1.0)
    assert score("preferentialAttachment") == 4.0
    assert score("totalNeighbours") == 2.0


def test_the_top_pairs_leave_out_the_engineer_who_shares_nothing(
    drevo_db: drevo.Drevo, tracker: list[str]
) -> None:
    rows = drevo_db.execute(
        "CALL drevo.linkprediction.top({labels: ['Engineer'], metric: 'commonNeighbours'}) "
        "YIELD node1, node2, score RETURN node1.name AS a, node2.name AS b, score"
    ).rows
    assert rows == [{"a": tracker[0], "b": tracker[1], "score": 2.0}]


def test_an_unknown_metric_is_refused(drevo_db: drevo.Drevo, tracker: list[str]) -> None:
    with pytest.raises(drevo.CypherError, match="metric must be 'jaccard', 'overlap' or 'cosine'"):
        drevo_db.execute("CALL drevo.similarity.neighbours({metric: 'euclid'})")
