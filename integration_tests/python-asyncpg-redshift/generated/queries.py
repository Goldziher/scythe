# scythe:provenance v=0.22.0 backend=python-asyncpg engine=redshift schema=sch3:a4457eae974a6707 queries=q1:1d594d539783fc08 options=opt1:cbf29ce484222325  # noqa: E501
import datetime  # noqa: F401
import decimal  # noqa: F401
import uuid  # noqa: F401
from dataclasses import dataclass
from enum import Enum  # noqa: F401
from typing import Any  # noqa: F401

from asyncpg import Connection  # noqa: F401


class ScytheNoRowsError(Exception):
    """Raised by a `:one` query when no row matches."""



@dataclass(frozen=True, slots=True)
class CreateOrderRow:
    """Row type for CreateOrder query."""

    id: int
    user_id: int
    total: decimal.Decimal
    notes: str | None
    created_at: datetime.datetime


async def create_order(conn: Connection, *, user_id: int, total: decimal.Decimal, notes: str | None) -> CreateOrderRow:
    """Execute CreateOrder query."""
    row = await conn.fetchrow(
        """INSERT INTO orders (user_id, total, notes)
VALUES ($1, $2, $3)
RETURNING id, user_id, total, notes, created_at""",
        user_id, total, notes,
    )
    if row is None:
        raise ScytheNoRowsError("CreateOrder: no rows returned")
    return CreateOrderRow(
        id=row["id"],
        user_id=row["user_id"],
        total=row["total"],
        notes=row["notes"],
        created_at=row["created_at"],
    )


@dataclass(frozen=True, slots=True)
class GetOrdersByUserRow:
    """Row type for GetOrdersByUser query."""

    id: int
    total: decimal.Decimal
    notes: str | None
    created_at: datetime.datetime


async def get_orders_by_user(conn: Connection, *, user_id: int) -> list[GetOrdersByUserRow]:
    """Execute GetOrdersByUser query."""
    rows = await conn.fetch(
        """SELECT id, total, notes, created_at FROM orders WHERE user_id = $1 ORDER BY created_at DESC""",
        user_id,
    )
    return [
        GetOrdersByUserRow(
            id=r["id"],
            total=r["total"],
            notes=r["notes"],
            created_at=r["created_at"],
        )
        for r in rows
    ]


@dataclass(frozen=True, slots=True)
class GetOrderTotalRow:
    """Row type for GetOrderTotal query."""

    total_sum: decimal.Decimal | None


async def get_order_total(conn: Connection, *, user_id: int) -> GetOrderTotalRow:
    """Execute GetOrderTotal query."""
    row = await conn.fetchrow(
        """SELECT SUM(total) AS total_sum FROM orders WHERE user_id = $1""",
        user_id,
    )
    if row is None:
        raise ScytheNoRowsError("GetOrderTotal: no rows returned")
    return GetOrderTotalRow(total_sum=row["total_sum"])


async def delete_orders_by_user(conn: Connection, *, user_id: int) -> int:
    """Execute DeleteOrdersByUser query."""
    result = await conn.execute(
        """DELETE FROM orders WHERE user_id = $1""",
        user_id,
    )
    return int(result.split()[-1])


@dataclass(frozen=True, slots=True)
class GetUserByIdRow:
    """Row type for GetUserById query."""

    id: int
    name: str
    email: str | None
    status: str
    created_at: datetime.datetime


async def get_user_by_id(conn: Connection, *, id: int) -> GetUserByIdRow:
    """Execute GetUserById query."""
    row = await conn.fetchrow(
        """SELECT id, name, email, status, created_at
FROM users
WHERE id = $1""",
        id,
    )
    if row is None:
        raise ScytheNoRowsError("GetUserById: no rows returned")
    return GetUserByIdRow(
        id=row["id"],
        name=row["name"],
        email=row["email"],
        status=row["status"],
        created_at=row["created_at"],
    )


@dataclass(frozen=True, slots=True)
class ListActiveUsersRow:
    """Row type for ListActiveUsers query."""

    id: int
    name: str
    email: str | None


async def list_active_users(conn: Connection, *, status: str) -> list[ListActiveUsersRow]:
    """Execute ListActiveUsers query."""
    rows = await conn.fetch(
        """SELECT id, name, email
FROM users
WHERE status = $1""",
        status,
    )
    return [
        ListActiveUsersRow(
            id=r["id"],
            name=r["name"],
            email=r["email"],
        )
        for r in rows
    ]


@dataclass(frozen=True, slots=True)
class CreateUserRow:
    """Row type for CreateUser query."""

    id: int
    name: str
    email: str | None
    status: str
    created_at: datetime.datetime


async def create_user(conn: Connection, *, name: str, email: str | None, status: str) -> CreateUserRow:
    """Execute CreateUser query."""
    row = await conn.fetchrow(
        """INSERT INTO users (name, email, status)
VALUES ($1, $2, $3)
RETURNING id, name, email, status, created_at""",
        name, email, status,
    )
    if row is None:
        raise ScytheNoRowsError("CreateUser: no rows returned")
    return CreateUserRow(
        id=row["id"],
        name=row["name"],
        email=row["email"],
        status=row["status"],
        created_at=row["created_at"],
    )


async def update_user_email(conn: Connection, *, email: str | None, id: int) -> None:
    """Execute UpdateUserEmail query."""
    await conn.execute(
        """UPDATE users SET email = $1 WHERE id = $2""",
        email, id,
    )


async def delete_user(conn: Connection, *, id: int) -> None:
    """Execute DeleteUser query."""
    await conn.execute(
        """DELETE FROM users WHERE id = $1""",
        id,
    )


@dataclass(frozen=True, slots=True)
class SearchUsersRow:
    """Row type for SearchUsers query."""

    id: int
    name: str
    email: str | None


async def search_users(conn: Connection, *, status: str) -> list[SearchUsersRow]:
    """Execute SearchUsers query."""
    rows = await conn.fetch(
        """SELECT id, name, email
FROM users
WHERE status = $1
ORDER BY name""",
        status,
    )
    return [SearchUsersRow(id=r["id"], name=r["name"], email=r["email"]) for r in rows]

