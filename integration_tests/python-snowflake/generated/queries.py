# scythe:provenance v=0.22.2 backend=python-snowflake engine=snowflake schema=sch3:c91500313602fb46 queries=q1:4bc3d50da85e2742 options=opt1:cbf29ce484222325  # noqa: E501
import datetime  # noqa: F401
import decimal  # noqa: F401
from dataclasses import dataclass
from enum import Enum  # noqa: F401
from typing import Any

import snowflake.connector  # noqa: F401

snowflake.connector.paramstyle = "qmark"  # this module emits qmark binds


class ScytheNoRowsError(Exception):
    """Raised by a `:one` query when no row matches."""


def _scythe_row(row: dict[str, Any] | tuple[Any, ...]) -> dict[str, Any]:
    """Index a Snowflake row by its lower-case column name."""
    if isinstance(row, dict):
        return {key.lower(): value for key, value in row.items()}
    raise TypeError("snowflake DictCursor returned a positional row")


def create_order(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    user_id: int,
    total: decimal.Decimal,
    notes: str | None,
) -> None:
    """Execute CreateOrder query."""
    cur = conn.cursor()
    cur.execute(
        """INSERT INTO orders (user_id, total, notes) VALUES (?, ?, ?)""",
        (user_id, total, notes),
    )


@dataclass(frozen=True, slots=True)
class GetOrdersByUserRow:
    """Row type for GetOrdersByUser query."""

    id: int
    total: decimal.Decimal
    notes: str | None
    created_at: datetime.datetime


def get_orders_by_user(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    user_id: int,
) -> list[GetOrdersByUserRow]:
    """Execute GetOrdersByUser query."""
    cur = conn.cursor(snowflake.connector.DictCursor)
    cur.execute(
        """SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC""",
        (user_id,),
    )
    rows = cur.fetchall()
    result: list[GetOrdersByUserRow] = []
    for r in rows:
        values = _scythe_row(r)
        result.append(GetOrdersByUserRow(
            id=values["id"],
            total=values["total"],
            notes=values["notes"],
            created_at=values["created_at"],
        ))
    return result


@dataclass(frozen=True, slots=True)
class GetOrderTotalRow:
    """Row type for GetOrderTotal query."""

    total_sum: decimal.Decimal | None


def get_order_total(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    user_id: int,
) -> GetOrderTotalRow:
    """Execute GetOrderTotal query."""
    cur = conn.cursor(snowflake.connector.DictCursor)
    cur.execute(
        """SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?""",
        (user_id,),
    )
    row = cur.fetchone()
    if row is None:
        raise ScytheNoRowsError("GetOrderTotal: no rows returned")
    values = _scythe_row(row)
    return GetOrderTotalRow(total_sum=values["total_sum"])


def delete_orders_by_user(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    user_id: int,
) -> int:
    """Execute DeleteOrdersByUser query."""
    cur = conn.cursor()
    cur.execute(
        """DELETE FROM orders WHERE id IN (SELECT id FROM orders WHERE user_id = ?)""",
        (user_id,),
    )
    return cur.rowcount or 0


@dataclass(frozen=True, slots=True)
class GetUserByIdRow:
    """Row type for GetUserById query."""

    id: int
    name: str
    email: str | None
    active: bool
    metadata: dict[str, object] | None
    created_at: datetime.datetime
    updated_at: datetime.datetime | None


def get_user_by_id(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    id: int,
) -> GetUserByIdRow:
    """Execute GetUserById query."""
    cur = conn.cursor(snowflake.connector.DictCursor)
    cur.execute(
        """SELECT id, name, email, active, metadata, created_at, updated_at FROM users WHERE id = ?""",
        (id,),
    )
    row = cur.fetchone()
    if row is None:
        raise ScytheNoRowsError("GetUserById: no rows returned")
    values = _scythe_row(row)
    return GetUserByIdRow(
        id=values["id"],
        name=values["name"],
        email=values["email"],
        active=values["active"],
        metadata=values["metadata"],
        created_at=values["created_at"],
        updated_at=values["updated_at"],
    )


@dataclass(frozen=True, slots=True)
class ListActiveUsersRow:
    """Row type for ListActiveUsers query."""

    id: int
    name: str
    email: str | None


def list_active_users(
    conn: snowflake.connector.SnowflakeConnection,
) -> list[ListActiveUsersRow]:
    """Execute ListActiveUsers query."""
    cur = conn.cursor(snowflake.connector.DictCursor)
    cur.execute("""SELECT id, name, email FROM users WHERE active = TRUE""")
    rows = cur.fetchall()
    result: list[ListActiveUsersRow] = []
    for r in rows:
        values = _scythe_row(r)
        result.append(ListActiveUsersRow(
            id=values["id"],
            name=values["name"],
            email=values["email"],
        ))
    return result


def create_user(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    name: str,
    email: str | None,
    active: bool,
) -> None:
    """Execute CreateUser query."""
    cur = conn.cursor()
    cur.execute(
        """INSERT INTO users (name, email, active) VALUES (?, ?, ?)""",
        (name, email, active),
    )


def update_user_email(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    email: str | None,
    id: int,
) -> None:
    """Execute UpdateUserEmail query."""
    cur = conn.cursor()
    cur.execute(
        """UPDATE users SET email = ?, updated_at = CURRENT_TIMESTAMP() WHERE id = ?""",
        (email, id),
    )


def delete_user(conn: snowflake.connector.SnowflakeConnection, *, id: int) -> None:
    """Execute DeleteUser query."""
    cur = conn.cursor()
    cur.execute("""DELETE FROM users WHERE id = ?""", (id,))


@dataclass(frozen=True, slots=True)
class SearchUsersRow:
    """Row type for SearchUsers query."""

    id: int
    name: str
    email: str | None


def search_users(
    conn: snowflake.connector.SnowflakeConnection,
    *,
    name: str,
) -> list[SearchUsersRow]:
    """Execute SearchUsers query."""
    cur = conn.cursor(snowflake.connector.DictCursor)
    cur.execute("""SELECT id, name, email FROM users WHERE name LIKE ?""", (name,))
    rows = cur.fetchall()
    result: list[SearchUsersRow] = []
    for r in rows:
        values = _scythe_row(r)
        result.append(SearchUsersRow(
            id=values["id"],
            name=values["name"],
            email=values["email"],
        ))
    return result

