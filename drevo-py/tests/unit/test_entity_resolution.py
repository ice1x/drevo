"""Unit tests for entity resolution from Python: `drevo.entity.candidates`,
`drevo.entity.merge`, `drevo.entity.aliases`, `drevo.entity.reject`,
`drevo.entity.fit` with the learned scorer, the `resolve` option of
`drevo.memory.rememberEntity` and `drevo.entity.normalise`, through the
Cypher API.

The fixture is a CBT journal's people: a therapist written down once in full
and once with initials, and a client named by faker.
"""

from __future__ import annotations

from typing import Any

import pytest
from faker import Faker
from hypothesis import given, settings
from hypothesis import strategies as st

import drevo

_CANDIDATES = (
    "CALL drevo.entity.candidates('Entity', $config) "
    "YIELD a, b, nameScore, vectorScore, score, reasons "
    "RETURN a.name AS a, b.name AS b, nameScore, vectorScore, score, reasons"
)

_MERGE = (
    "MATCH (k:Entity {name: $keep}) "
    "MATCH (d:Entity) WHERE d.name IN $drops "
    "WITH k, collect(d) AS ds "
    "CALL drevo.entity.merge(k, ds, $config) "
    "YIELD kept, merged, relationshipsMoved, propertiesMerged "
    "RETURN kept.name AS kept, kept.aliases AS aliases, merged, relationshipsMoved, "
    "propertiesMerged"
)

_REJECT = (
    "MATCH (a:Entity {name: $a}), (b:Entity {name: $b}) "
    "CALL drevo.entity.reject(a, b) YIELD created RETURN created"
)

# Every pair of the label, whatever its score.
_EVERY_PAIR = {"blocking": "none", "threshold": 0.0}


def _remember(db: drevo.Drevo, name: str, kind: str = "PERSON", options: Any = None) -> Any:
    [row] = db.execute(
        "CALL drevo.memory.rememberEntity(null, $name, $kind, null, $options) YIELD node "
        "RETURN id(node) AS id, node.name AS name",
        {"name": name, "kind": kind, "options": options},
    ).rows
    return row


@pytest.fixture
def journal(drevo_db: drevo.Drevo, fake: Faker) -> dict[str, str]:
    """«Анна Петровна Смирнова», «А. П. Смирнова» and a faker client."""
    names = {
        "full": "Анна Петровна Смирнова",
        "initials": "А. П. Смирнова",
        "client": fake.unique.name(),
    }
    for name in names.values():
        _remember(drevo_db, name)
    return names


def test_candidates_pair_the_two_spellings(drevo_db: drevo.Drevo, journal: dict[str, str]) -> None:
    rows = drevo_db.execute(_CANDIDATES, {"config": {"blocking": "token"}}).rows
    pair = [r for r in rows if {r["a"], r["b"]} == {journal["full"], journal["initials"]}]
    assert len(pair) == 1, rows
    assert isinstance(pair[0]["nameScore"], float)
    assert pair[0]["vectorScore"] is None
    assert all(isinstance(reason, str) for reason in pair[0]["reasons"])
    assert "shared_token:смирнова" in pair[0]["reasons"]


def test_merge_records_the_dropped_name_as_an_alias(
    drevo_db: drevo.Drevo, journal: dict[str, str]
) -> None:
    [row] = drevo_db.execute(
        _MERGE, {"keep": journal["full"], "drops": [journal["initials"]], "config": None}
    ).rows
    assert row["kept"] == journal["full"]
    assert row["aliases"] == [journal["initials"]]
    assert row["merged"] == 1
    [found] = drevo_db.execute(
        "CALL drevo.entity.aliases($name) YIELD entity, aliases "
        "RETURN entity.name AS name, aliases",
        {"name": "а.п. смирнова"},
    ).rows
    assert found == {"name": journal["full"], "aliases": [journal["initials"]]}


def test_merge_of_different_types_is_refused(drevo_db: drevo.Drevo, fake: Faker) -> None:
    city = fake.unique.city()
    keep = _remember(drevo_db, city, "PERSON")["id"]
    place = _remember(drevo_db, city, "LOCATION")["id"]
    with pytest.raises(drevo.CypherError, match="cannot merge nodes of different types"):
        drevo_db.execute(
            "CALL drevo.entity.merge($keep, [$place]) YIELD merged RETURN merged",
            {"keep": keep, "place": place},
        )


def _pairs(db: drevo.Drevo) -> set[frozenset[str]]:
    rows = db.execute(_CANDIDATES, {"config": _EVERY_PAIR}).rows
    return {frozenset((r["a"], r["b"])) for r in rows}


def test_a_rejected_pair_is_not_offered_again(
    drevo_db: drevo.Drevo, journal: dict[str, str]
) -> None:
    therapist_and_client = frozenset((journal["full"], journal["client"]))
    assert therapist_and_client in _pairs(drevo_db)
    first = drevo_db.execute(_REJECT, {"a": journal["full"], "b": journal["client"]}).rows
    assert first == [{"created": True}]
    # The decision is known, whichever of the two is named first.
    again = drevo_db.execute(_REJECT, {"a": journal["client"], "b": journal["full"]}).rows
    assert again == [{"created": False}]
    pairs = _pairs(drevo_db)
    assert therapist_and_client not in pairs
    assert frozenset((journal["full"], journal["initials"])) in pairs


def test_merge_of_a_rejected_pair_needs_force(
    drevo_db: drevo.Drevo, journal: dict[str, str]
) -> None:
    drevo_db.execute(_REJECT, {"a": journal["full"], "b": journal["client"]})
    merge = {"keep": journal["full"], "drops": [journal["client"]]}
    with pytest.raises(drevo.CypherError, match="the pair was rejected"):
        drevo_db.execute(_MERGE, {**merge, "config": None})
    [row] = drevo_db.execute(_MERGE, {**merge, "config": {"force": True}}).rows
    assert row["merged"] == 1
    assert drevo_db.execute("MATCH ()-[r:NOT_SAME_AS]->() RETURN count(r) AS n").rows == [{"n": 0}]


_FIT = (
    "CALL drevo.entity.fit('Entity', $config) "
    "YIELD positives, negatives, accuracy, features, coefficients, intercept "
    "RETURN positives, negatives, accuracy, features, coefficients, intercept"
)


def _reviewed_clients(db: drevo.Drevo, fake: Faker, pairs: int) -> None:
    """`pairs` clients each recorded once as "first last" and once as "last
    first" and merged, and `pairs` relatives told apart by their initials."""
    for _ in range(pairs):
        first, last = fake.unique.first_name(), fake.unique.last_name()
        _remember(db, f"{first} {last}")
        _remember(db, f"{last} {first}")
        db.execute(
            _MERGE, {"keep": f"{first} {last}", "drops": [f"{last} {first}"], "config": None}
        )
        family = fake.unique.last_name()
        _remember(db, f"A. B. {family}")
        _remember(db, f"C. D. {family}")
        db.execute(_REJECT, {"a": f"A. B. {family}", "b": f"C. D. {family}"})


def test_fit_learns_from_merged_and_rejected_pairs(drevo_db: drevo.Drevo, fake: Faker) -> None:
    _reviewed_clients(drevo_db, fake, 5)
    [row] = drevo_db.execute(_FIT, {"config": None}).rows
    assert (row["positives"], row["negatives"]) == (5, 5)
    assert row["accuracy"] == 1.0
    assert row["features"][-1] == "initials_conflict"
    assert len(row["coefficients"]) == len(row["features"])
    assert all(isinstance(c, float) for c in row["coefficients"])
    # The same reviewed pairs give the same model.
    assert drevo_db.execute(_FIT, {"config": None}).rows == [row]


def test_the_learned_scorer_offers_swapped_names(drevo_db: drevo.Drevo, fake: Faker) -> None:
    _reviewed_clients(drevo_db, fake, 5)
    drevo_db.execute(_FIT, {"config": None})
    first, last = fake.unique.first_name(), fake.unique.last_name()
    _remember(drevo_db, f"{first} {last}")
    _remember(drevo_db, f"{last} {first}")
    wanted = frozenset((f"{first} {last}", f"{last} {first}"))
    learned = drevo_db.execute(
        _CANDIDATES, {"config": {"blocking": "token", "scorer": "learned"}}
    ).rows
    assert wanted in {frozenset((r["a"], r["b"])) for r in learned}, learned


def test_the_learned_scorer_without_a_model_names_fit(drevo_db: drevo.Drevo) -> None:
    with pytest.raises(drevo.CypherError, match=r"call drevo\.entity\.fit\('Entity'\) first"):
        drevo_db.execute(_CANDIDATES, {"config": {"scorer": "learned"}})


def test_remember_with_resolve_alias_reuses_the_kept_node(
    drevo_db: drevo.Drevo, journal: dict[str, str]
) -> None:
    drevo_db.execute(
        _MERGE, {"keep": journal["full"], "drops": [journal["initials"]], "config": None}
    )
    kept = _remember(drevo_db, journal["full"])["id"]
    again = _remember(drevo_db, "А.П. Смирнова", options={"resolve": "alias"})
    assert again["id"] == kept


@settings(max_examples=60, deadline=None)
@given(name=st.text(max_size=40))
def test_normalise_is_idempotent(name: str) -> None:
    with drevo.Drevo.open_in_memory() as db:
        [row] = db.execute(
            "WITH drevo.entity.normalise($name) AS once "
            "RETURN once, drevo.entity.normalise(once) AS twice",
            {"name": name},
        ).rows
    assert row["once"] == row["twice"]


@settings(max_examples=25, deadline=None)
@given(
    links=st.lists(
        st.tuples(st.sampled_from(["keep", "drop"]), st.sampled_from(["KNOWS", "TREATS"])),
        max_size=8,
    )
)
def test_merge_keeps_every_relationship_but_duplicates(links: list[tuple[str, str]]) -> None:
    """Relationships to one neighbour: after the merge the kept node has one
    per distinct type, and `relationshipsMoved` counts the moved ones."""
    with drevo.Drevo.open_in_memory() as db:
        for name in ["Анна Смирнова", "А. Смирнова", "Клиент"]:
            _remember(db, name)
        for owner, kind in links:
            name = "Анна Смирнова" if owner == "keep" else "А. Смирнова"
            db.execute(
                f"MATCH (o:Entity {{name: $name}}), (c:Entity {{name: 'Клиент'}}) "
                f"CREATE (o)-[:{kind}]->(c)",
                {"name": name},
            )
        [row] = db.execute(
            _MERGE, {"keep": "Анна Смирнова", "drops": ["А. Смирнова"], "config": None}
        ).rows
        [after] = db.execute(
            "MATCH (:Entity {name: 'Анна Смирнова'})-[r]->(:Entity {name: 'Клиент'}) "
            "RETURN count(r) AS n"
        ).rows
    keep_kinds = {kind for owner, kind in links if owner == "keep"}
    drop_kinds = {kind for owner, kind in links if owner == "drop"}
    keep_count = sum(1 for owner, _ in links if owner == "keep")
    assert after["n"] == keep_count + len(drop_kinds - keep_kinds)
    assert row["relationshipsMoved"] == len(drop_kinds - keep_kinds)
