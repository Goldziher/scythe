# scythe:provenance v=0.21.1 backend=python-aiosqlite engine=sqlite schema=sch3:588fb635332179bc queries=q1:f7199f36438b6396 options=opt1:cbf29ce484222325  # noqa: E501
from dataclasses import dataclass
from enum import Enum  # noqa: F401

import decimal
import aiosqlite  # noqa: F401


class ScytheNoRowsError(Exception):
    """Raised by a `:one` query when no row matches."""



async def create_order(conn: aiosqlite.Connection, *, user_id: int, total: float, notes: str | None) -> None:
    """Execute CreateOrder query."""
    await conn.execute("""INSERT INTO orders (user_id, total, notes) VALUES (?, ?, ?)""", (user_id, total, notes))


@dataclass(frozen=True, slots=True)
class GetOrdersByUserRow:
    """Row type for GetOrdersByUser query."""

    id: int
    total: float
    notes: str | None
    created_at: str


async def get_orders_by_user(conn: aiosqlite.Connection, *, user_id: int) -> list[GetOrdersByUserRow]:
    """Execute GetOrdersByUser query."""
    async with conn.execute("""SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC""", (user_id,)) as cursor:
        rows = await cursor.fetchall()
    return [
        GetOrdersByUserRow(
            id=r[0],
            total=r[1],
            notes=r[2],
            created_at=r[3],
        )
        for r in rows
    ]


@dataclass(frozen=True, slots=True)
class GetOrderTotalRow:
    """Row type for GetOrderTotal query."""

    total_sum: float | None


async def get_order_total(conn: aiosqlite.Connection, *, user_id: int) -> GetOrderTotalRow:
    """Execute GetOrderTotal query."""
    async with conn.execute("""SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?""", (user_id,)) as cursor:
        row = await cursor.fetchone()
    if row is None:
        raise ScytheNoRowsError("GetOrderTotal: no rows returned")
    return GetOrderTotalRow(total_sum=row[0])


async def delete_orders_by_user(conn: aiosqlite.Connection, *, user_id: int) -> int:
    """Execute DeleteOrdersByUser query."""
    cursor = await conn.execute("""DELETE FROM orders WHERE user_id = ?""", (user_id,))
    return cursor.rowcount


@dataclass(frozen=True, slots=True)
class GetUserByIdRow:
    """Row type for GetUserById query."""

    id: int
    name: str
    email: str | None
    status: str
    created_at: str


async def get_user_by_id(conn: aiosqlite.Connection, *, id: int) -> GetUserByIdRow:
    """Execute GetUserById query."""
    async with conn.execute("""SELECT id, name, email, status, created_at FROM users WHERE id = ?""", (id,)) as cursor:
        row = await cursor.fetchone()
    if row is None:
        raise ScytheNoRowsError("GetUserById: no rows returned")
    return GetUserByIdRow(
        id=row[0],
        name=row[1],
        email=row[2],
        status=row[3],
        created_at=row[4],
    )


@dataclass(frozen=True, slots=True)
class ListActiveUsersRow:
    """Row type for ListActiveUsers query."""

    id: int
    name: str
    email: str | None


async def list_active_users(conn: aiosqlite.Connection, *, status: str) -> list[ListActiveUsersRow]:
    """Execute ListActiveUsers query."""
    async with conn.execute("""SELECT id, name, email FROM users WHERE status = ?""", (status,)) as cursor:
        rows = await cursor.fetchall()
    return [ListActiveUsersRow(id=r[0], name=r[1], email=r[2]) for r in rows]


async def create_user(conn: aiosqlite.Connection, *, name: str, email: str | None, status: str) -> None:
    """Execute CreateUser query."""
    await conn.execute("""INSERT INTO users (name, email, status) VALUES (?, ?, ?)""", (name, email, status))


async def update_user_email(conn: aiosqlite.Connection, *, email: str | None, id: int) -> None:
    """Execute UpdateUserEmail query."""
    await conn.execute("""UPDATE users SET email = ? WHERE id = ?""", (email, id))


async def delete_user(conn: aiosqlite.Connection, *, id: int) -> None:
    """Execute DeleteUser query."""
    await conn.execute("""DELETE FROM users WHERE id = ?""", (id,))


@dataclass(frozen=True, slots=True)
class SearchUsersRow:
    """Row type for SearchUsers query."""

    id: int
    name: str
    email: str | None


async def search_users(conn: aiosqlite.Connection, *, name: str) -> list[SearchUsersRow]:
    """Execute SearchUsers query."""
    async with conn.execute("""SELECT id, name, email FROM users WHERE name LIKE ?""", (name,)) as cursor:
        rows = await cursor.fetchall()
    return [SearchUsersRow(id=r[0], name=r[1], email=r[2]) for r in rows]

