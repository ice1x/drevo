"""Unit tests for FastRP structural embeddings from Python:
`drevo.embed.fastrp` and `drevo.embed.fastrp.write`, through the Cypher API.

The fixture is a story editor: two books, each with faker-named characters
who appear in the book's chapters. A character's neighbourhood is its own
book, so its nearest character by embedding is from the same book.
"""

from __future__ import annotations

import math

import pytest
from faker import Faker

import drevo

BOOKS = ("first", "second")
CHARACTERS = 4
CHAPTERS = 3


@pytest.fixture
def story(drevo_db: drevo.Drevo, fake: Faker) -> dict[str, str]:
    """Character name -> book; every character appears in every chapter of its book."""
    books: dict[str, str] = {}
    for book in BOOKS:
        names = [fake.unique.first_name() for _ in range(CHARACTERS)]
        drevo_db.execute(
            "CREATE (b:Book {name: $book}) "
            "WITH b UNWIND range(1, $chapters) AS i "
            "CREATE (c:Chapter {name: $book + ' ' + toString(i)})-[:IN]->(b) "
            "WITH c UNWIND $names AS name "
            "MERGE (p:Character {name: name}) CREATE (p)-[:APPEARS_IN]->(c)",
            {"book": book, "chapters": CHAPTERS, "names": names},
        )
        books.update(dict.fromkeys(names, book))
    return books


def embeddings(db: drevo.Drevo, config: dict[str, object]) -> dict[str, list[float]]:
    rows = db.execute(
        "CALL drevo.embed.fastrp($config) YIELD node, embedding "
        "RETURN node.name AS name, embedding",
        {"config": config},
    ).rows
    return {row["name"]: row["embedding"] for row in rows}


def cosine(a: list[float], b: list[float]) -> float:
    dot = sum(x * y for x, y in zip(a, b))
    return dot / (math.sqrt(sum(x * x for x in a)) * math.sqrt(sum(y * y for y in b)))


def test_a_character_is_nearest_to_one_of_its_own_book(
    drevo_db: drevo.Drevo, story: dict[str, str]
) -> None:
    vectors = embeddings(drevo_db, {"dimension": 64, "randomSeed": 7})
    assert all(len(v) == 64 for v in vectors.values())
    for name, book in story.items():
        others = [o for o in story if o != name]
        nearest = max(others, key=lambda o: cosine(vectors[name], vectors[o]))
        assert story[nearest] == book, f"{name} is nearest to {nearest}"


def test_the_same_seed_gives_the_same_vectors(drevo_db: drevo.Drevo, story: dict[str, str]) -> None:
    config = {"dimension": 16, "randomSeed": 11, "labels": ["Character"]}
    assert embeddings(drevo_db, config) == embeddings(drevo_db, config)
    assert set(embeddings(drevo_db, config)) == set(story)


def test_write_stores_the_streamed_vectors(drevo_db: drevo.Drevo, story: dict[str, str]) -> None:
    config = {"dimension": 16, "randomSeed": 5, "labels": ["Character"]}
    streamed = embeddings(drevo_db, config)
    written = drevo_db.execute(
        "CALL drevo.embed.fastrp.write($config) YIELD nodesWritten, dimension, writeProperty "
        "RETURN nodesWritten, dimension, writeProperty",
        {"config": {**config, "writeProperty": "structure"}},
    ).rows
    assert written == [{"nodesWritten": len(story), "dimension": 16, "writeProperty": "structure"}]
    rows = drevo_db.execute("MATCH (p:Character) RETURN p.name AS name, p.structure AS v").rows
    assert {row["name"]: row["v"] for row in rows} == streamed


def test_write_without_a_property_is_refused(drevo_db: drevo.Drevo, story: dict[str, str]) -> None:
    with pytest.raises(drevo.CypherError, match="writeProperty is required"):
        drevo_db.execute("CALL drevo.embed.fastrp.write({dimension: 8})")
