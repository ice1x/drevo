"""Unit tests for the scope decider of `drevo.rag.context` from Python:
`scopeDecider`, the `decider` column and `drevo.rag.fitScope`, through the
Cypher API.

An embedded handle has no text embedder, so the learned decider has no
question vector and the rules decide; a fit is refused. The fixture is an IT
task manager: a faker-named release manager with a phone number and the
tickets they work on.
"""

from __future__ import annotations

import pytest
from faker import Faker

import drevo

_CONTEXT = "CALL drevo.rag.context($query, $config) YIELD scope, decider RETURN scope, decider"
_FIT = "CALL drevo.rag.fitScope($examples, $config) YIELD local RETURN local"


@pytest.fixture
def tracker(drevo_db: drevo.Drevo, fake: Faker) -> str:
    """A release manager and two tickets; returns the manager's name."""
    name = fake.unique.first_name()
    drevo_db.execute(
        "CREATE (p:Person {name: $name, phone: $phone}), "
        "(a:Ticket {title: 'MO-7 iOS release build'}), "
        "(b:Ticket {title: 'MO-12 Mobile release notes'}), "
        "(p)-[:WORKS_ON]->(a), (p)-[:WORKS_ON]->(b)",
        {"name": name, "phone": fake.phone_number()},
    )
    return name


def test_a_named_scope_has_no_decider(drevo_db: drevo.Drevo, tracker: str) -> None:
    rows = drevo_db.execute(_CONTEXT, {"query": tracker, "config": {"scope": "local"}}).rows
    assert rows == [{"scope": "local", "decider": None}]


def test_auto_reports_the_rules(drevo_db: drevo.Drevo, tracker: str) -> None:
    rows = drevo_db.execute(_CONTEXT, {"query": tracker, "config": {"scope": "auto"}}).rows
    assert rows[0]["decider"] == "rules"


def test_the_learned_decider_without_an_embedder_leaves_it_to_the_rules(
    drevo_db: drevo.Drevo, tracker: str
) -> None:
    config = {"scope": "auto", "scopeDecider": "learned"}
    rows = drevo_db.execute(_CONTEXT, {"query": f"what is {tracker}'s phone", "config": config})
    assert rows.rows[0]["decider"] == "rules"


def test_an_unknown_decider_is_refused(drevo_db: drevo.Drevo, tracker: str) -> None:
    with pytest.raises(drevo.CypherError, match="scopeDecider must be 'rules' or 'learned'"):
        drevo_db.execute(
            _CONTEXT, {"query": tracker, "config": {"scope": "auto", "scopeDecider": "magic"}}
        )


def test_a_fit_needs_an_embedder(drevo_db: drevo.Drevo, fake: Faker) -> None:
    examples = [{"query": fake.sentence(), "scope": scope} for scope in ("local", "global") * 5]
    with pytest.raises(drevo.CypherError, match="embed"):
        drevo_db.execute(_FIT, {"examples": examples, "config": None})


def test_a_bad_example_is_named_by_its_place(drevo_db: drevo.Drevo, fake: Faker) -> None:
    examples = [{"query": fake.sentence(), "scope": "local"}, {"query": fake.sentence()}]
    with pytest.raises(drevo.CypherError, match="example 2: scope must be 'local' or 'global'"):
        drevo_db.execute(_FIT, {"examples": examples, "config": None})
