"""Integration tests for scythe-generated psycopg3 queries with Msgspec row types."""

import asyncio
import os
import re
import sys
import uuid
from decimal import Decimal
from pathlib import Path

import msgspec
import psycopg

from generated.queries import (
    CreateOrderRow,
    CreateUserRow,
    GetOrdersByUserRow,
    GetUserByIdRow,
    ListActiveUsersRow,
    ScytheNoRowsError,
    UserAddress,
    UserStatus,
    create_order,
    create_user,
    delete_orders_by_user,
    delete_user,
    get_orders_by_user,
    get_user_by_id,
    list_active_users,
    encode_bigint_list,
    encode_nullable_bigint_list,
    encode_nullable_status_list,
    encode_status_list,
    encode_text_list,
    encode_uuid_list,
    list_user_ids_by_ids,
    list_user_ids_by_statuses,
    round_trip_user_address,
)


SCHEMA_PATH = Path(__file__).parent.parent / "sql" / "pg" / "schema.sql"


def get_database_url() -> str:
    """Read DATABASE_URL from environment."""
    url = os.environ.get("DATABASE_URL")
    if not url:
        print("ERROR: DATABASE_URL environment variable is not set", file=sys.stderr)
        sys.exit(1)
    return url


def split_sql_statements(sql: str) -> list[str]:
    """Split a SQL script into statements on top-level ';' only.

    A naive `sql.split(";")` breaks on a ';' inside a string literal, a
    PostgreSQL `$$ ... $$` dollar-quoted function body, or a '--' line
    comment (an apostrophe in a comment must not open a phantom string --
    board #224 follow-up). This tracks that state instead so none of those
    split the statement in half. '/* ... */' block comments are not
    handled -- no schema under integration_tests/sql/ uses them today.
    """
    statements: list[str] = []
    current: list[str] = []
    in_single = False
    in_double = False
    in_line_comment = False
    dollar_tag: str | None = None
    i = 0
    length = len(sql)
    while i < length:
        ch = sql[i]
        if in_line_comment:
            current.append(ch)
            if ch == "\n":
                in_line_comment = False
            i += 1
            continue
        if dollar_tag is not None:
            current.append(ch)
            if ch == "$" and sql.startswith(dollar_tag, i):
                current.append(dollar_tag[1:])
                i += len(dollar_tag)
                continue
            i += 1
            continue
        if in_single:
            current.append(ch)
            if ch == "'":
                in_single = False
            i += 1
            continue
        if in_double:
            current.append(ch)
            if ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "-" and sql[i + 1 : i + 2] == "-":
            in_line_comment = True
            current.append(ch)
            i += 1
            continue
        if ch == "'":
            in_single = True
            current.append(ch)
            i += 1
            continue
        if ch == '"':
            in_double = True
            current.append(ch)
            i += 1
            continue
        if ch == "$":
            match = re.match(r"\$[A-Za-z0-9_]*\$", sql[i:])
            if match:
                dollar_tag = match.group(0)
                current.append(dollar_tag)
                i += len(dollar_tag)
                continue
        if ch == ";":
            statements.append("".join(current))
            current = []
            i += 1
            continue
        current.append(ch)
        i += 1
    if "".join(current).strip():
        statements.append("".join(current))
    return [s.strip() for s in statements if s.strip()]


async def setup_schema(conn: psycopg.AsyncConnection) -> None:
    """Drop all tables and recreate schema from SQL file."""
    await conn.execute("DROP TABLE IF EXISTS user_tags CASCADE")
    await conn.execute("DROP TABLE IF EXISTS tags CASCADE")
    await conn.execute("DROP TABLE IF EXISTS orders CASCADE")
    await conn.execute("DROP TABLE IF EXISTS users CASCADE")
    await conn.execute("DROP TYPE IF EXISTS user_status CASCADE")
    await conn.execute("DROP TYPE IF EXISTS user_address CASCADE")
    schema_sql = SCHEMA_PATH.read_text()
    await conn.execute(schema_sql)
    await conn.commit()



async def test_row_types_are_msgspec_structs() -> None:

    """Verify generated row types are msgspec Struct subclasses."""
    for row_cls in (CreateUserRow, GetUserByIdRow, ListActiveUsersRow, CreateOrderRow, GetOrdersByUserRow):
        assert issubclass(row_cls, msgspec.Struct), (
            f"Expected {row_cls.__name__} to be a msgspec.Struct subclass, got {row_cls.__bases__}"
        )
    print("PASS: Row types are msgspec Struct subclasses")



async def test_create_user(conn: psycopg.AsyncConnection) -> int:
    """Test CreateUser query. Returns created user ID."""
    user = await create_user(
        conn, name="Alice", email="alice@example.com", status=UserStatus.ACTIVE
    )
    assert isinstance(user, msgspec.Struct), f"Expected msgspec.Struct instance, got {type(user)}"
    assert user.name == "Alice", f"Expected name 'Alice', got '{user.name}'"
    assert user.email == "alice@example.com", f"Expected email 'alice@example.com', got '{user.email}'"
    assert user.status == UserStatus.ACTIVE or user.status == "active", (
        f"Expected status 'active', got '{user.status}'"
    )
    await conn.commit()
    print("PASS: CreateUser")
    return user.id


async def test_get_user_by_id(conn: psycopg.AsyncConnection, user_id: int) -> None:
    """Test GetUserById query."""
    user = await get_user_by_id(conn, id=user_id)
    assert isinstance(user, msgspec.Struct), f"Expected msgspec.Struct instance, got {type(user)}"
    assert user.name == "Alice", f"Expected name 'Alice', got '{user.name}'"
    assert user.id == user_id, f"Expected id {user_id}, got {user.id}"
    print("PASS: GetUserById")


async def test_list_active_users(conn: psycopg.AsyncConnection) -> None:
    """Test ListActiveUsers query."""
    users = await list_active_users(conn, status=UserStatus.ACTIVE)
    assert len(users) >= 1, f"Expected at least 1 active user, got {len(users)}"
    assert isinstance(users[0], msgspec.Struct), f"Expected msgspec.Struct instance, got {type(users[0])}"
    names = [u.name for u in users]
    assert "Alice" in names, f"Expected 'Alice' in active users, got {names}"
    print("PASS: ListActiveUsers")


async def test_create_order(conn: psycopg.AsyncConnection, user_id: int) -> int:
    """Test CreateOrder query. Returns created order ID."""
    order = await create_order(
        conn, user_id=user_id, total=Decimal("49.99"), notes="Test order"
    )
    assert order is not None, "CreateOrder returned None"
    assert isinstance(order, msgspec.Struct), f"Expected msgspec.Struct instance, got {type(order)}"
    assert order.user_id == user_id, f"Expected user_id {user_id}, got {order.user_id}"
    assert order.notes == "Test order", f"Expected notes 'Test order', got '{order.notes}'"
    await conn.commit()
    print("PASS: CreateOrder")
    return order.id


async def test_get_orders_by_user(conn: psycopg.AsyncConnection, user_id: int, order_id: int) -> None:
    """Test GetOrdersByUser query."""
    orders = await get_orders_by_user(conn, user_id=user_id)
    assert len(orders) >= 1, f"Expected at least 1 order, got {len(orders)}"
    assert isinstance(orders[0], msgspec.Struct), f"Expected msgspec.Struct instance, got {type(orders[0])}"
    assert orders[0].notes == "Test order", f"Expected notes 'Test order', got '{orders[0].notes}'"
    assert any(o.id == order_id for o in orders), f"Expected order {order_id} in results, got {[o.id for o in orders]}"
    print("PASS: GetOrdersByUser")

async def test_list_params(conn) -> None:
    """Bind lists to PostgreSQL array parameters."""
    statuses = [UserStatus.ACTIVE, UserStatus.BANNED]
    user_ids = [row.id for row in await list_user_ids_by_statuses(conn, statuses=statuses)]
    assert user_ids, "list_user_ids_by_statuses returned no rows"
    assert [row.id for row in await list_user_ids_by_ids(conn, ids=user_ids)] == user_ids
    assert await list_user_ids_by_ids(conn, ids=[]) == []
    bigints = await encode_bigint_list(conn, p1=[1, -2, 9_223_372_036_854_775_807])
    assert bigints.encoded == "[1, -2, 9223372036854775807]", bigints.encoded
    texts = await encode_text_list(conn, p1=['a"b', "c\\d", "e,f", "{g}", "NULL", "", " h "])
    assert texts.encoded == '["a\\"b", "c\\\\d", "e,f", "{g}", "NULL", "", " h "]', texts.encoded
    uuids = await encode_uuid_list(
        conn,
        p1=[uuid.UUID("11111111-1111-1111-1111-111111111111"), uuid.UUID("22222222-2222-2222-2222-222222222222")],
    )
    assert uuids.encoded == '["11111111-1111-1111-1111-111111111111", "22222222-2222-2222-2222-222222222222"]', uuids.encoded
    encoded_statuses = await encode_status_list(conn, p1=statuses)
    assert encoded_statuses.encoded == '["active", "banned"]', encoded_statuses.encoded
    nullable_statuses = await encode_nullable_status_list(conn, p1=[UserStatus.ACTIVE, None])
    nullable_bigints = await encode_nullable_bigint_list(conn, p1=[1, None])
    nullables = f"{nullable_statuses.encoded}{nullable_bigints.encoded}"
    assert nullables == '["active", null][1, null]', nullables
    await conn.commit()
    print("PASS: ListParams")

async def test_round_trip_user_address(conn) -> None:
    """Round-trip a nullable PostgreSQL composite through generated bindings."""
    address = UserAddress(street='12 "Main", Apt \\3', city="", zip="10115")
    present = await round_trip_user_address(conn, address=address)
    assert present.address == address, f"Expected {address!r}, got {present.address!r}"
    absent = await round_trip_user_address(conn, address=None)
    assert absent.address is None, f"Expected None, got {absent.address!r}"
    await conn.commit()
    print("PASS: RoundTripUserAddress")


async def test_delete_user(conn: psycopg.AsyncConnection, user_id: int) -> None:
    """Test DeleteUser query."""
    # Delete orders first due to FK constraint
    await delete_orders_by_user(conn, user_id=user_id)
    await delete_user(conn, id=user_id)
    await conn.commit()
    try:
        user = await get_user_by_id(conn, id=user_id)
    except ScytheNoRowsError:
        pass
    else:
        raise AssertionError(f"Expected user to be deleted, but got {user}")
    print("PASS: DeleteUser")


async def run_tests() -> None:
    """Run all integration tests."""
    database_url = get_database_url()
    async with await psycopg.AsyncConnection.connect(database_url) as conn:
        await setup_schema(conn)

        await test_row_types_are_msgspec_structs()
        user_id = await test_create_user(conn)
        await test_get_user_by_id(conn, user_id)
        await test_list_active_users(conn)
        order_id = await test_create_order(conn, user_id)
        await test_get_orders_by_user(conn, user_id, order_id)
        await test_round_trip_user_address(conn)
        await test_list_params(conn)
        await test_delete_user(conn, user_id)

    print("\nALL TESTS PASSED")


if __name__ == "__main__":
    try:
        asyncio.run(run_tests())
    except Exception as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
