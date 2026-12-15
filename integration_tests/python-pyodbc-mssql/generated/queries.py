# scythe:provenance v=0.22.0 backend=python-pyodbc engine=mssql schema=sch3:f761f948742217a4 queries=q1:e28b6d666ef6b1da options=opt1:cbf29ce484222325  # noqa: E501
import datetime  # noqa: F401
import decimal  # noqa: F401
from dataclasses import dataclass
from enum import Enum  # noqa: F401

import pyodbc  # noqa: F401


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


def create_order(conn: pyodbc.Connection, *, id: int, user_id: int, total: decimal.Decimal, notes: str | None) -> CreateOrderRow:
    """Execute CreateOrder query."""
    cursor = conn.cursor()
    cursor.execute(
        """INSERT INTO orders (id, user_id, total, notes)
OUTPUT INSERTED.id, INSERTED.user_id, INSERTED.total, INSERTED.notes, INSERTED.created_at
VALUES (?, ?, ?, ?)""",
        (id, user_id, total, notes),
    )
    row = cursor.fetchone()
    if row is None:
        raise ScytheNoRowsError("CreateOrder: no rows returned")
    return CreateOrderRow(
        id=row[0],
        user_id=row[1],
        total=row[2],
        notes=row[3],
        created_at=row[4],
    )


@dataclass(frozen=True, slots=True)
class GetOrdersByUserRow:
    """Row type for GetOrdersByUser query."""

    id: int
    total: decimal.Decimal
    notes: str | None
    created_at: datetime.datetime


def get_orders_by_user(conn: pyodbc.Connection, *, user_id: int) -> list[GetOrdersByUserRow]:
    """Execute GetOrdersByUser query."""
    cursor = conn.cursor()
    cursor.execute(
        """SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC""",
        (user_id,),
    )
    rows = cursor.fetchall()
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

    total_sum: decimal.Decimal | None


def get_order_total(conn: pyodbc.Connection, *, user_id: int) -> GetOrderTotalRow:
    """Execute GetOrderTotal query."""
    cursor = conn.cursor()
    cursor.execute(
        """SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?""",
        (user_id,),
    )
    row = cursor.fetchone()
    if row is None:
        raise ScytheNoRowsError("GetOrderTotal: no rows returned")
    return GetOrderTotalRow(total_sum=row[0])


def delete_orders_by_user(conn: pyodbc.Connection, *, user_id: int) -> int:
    """Execute DeleteOrdersByUser query."""
    cursor = conn.cursor()
    cursor.execute("""DELETE FROM orders WHERE user_id = ?""", (user_id,))
    conn.commit()
    return cursor.rowcount


@dataclass(frozen=True, slots=True)
class GetUserByIdRow:
    """Row type for GetUserById query."""

    id: int
    name: str
    email: str | None
    active: bool
    created_at: datetime.datetime


def get_user_by_id(conn: pyodbc.Connection, *, id: int) -> GetUserByIdRow:
    """Execute GetUserById query."""
    cursor = conn.cursor()
    cursor.execute(
        """SELECT id, name, email, active, created_at FROM users WHERE id = ?""",
        (id,),
    )
    row = cursor.fetchone()
    if row is None:
        raise ScytheNoRowsError("GetUserById: no rows returned")
    return GetUserByIdRow(
        id=row[0],
        name=row[1],
        email=row[2],
        active=row[3],
        created_at=row[4],
    )


@dataclass(frozen=True, slots=True)
class ListActiveUsersRow:
    """Row type for ListActiveUsers query."""

    id: int
    name: str
    email: str | None


def list_active_users(conn: pyodbc.Connection) -> list[ListActiveUsersRow]:
    """Execute ListActiveUsers query."""
    cursor = conn.cursor()
    cursor.execute(
        """SELECT id, name, email FROM users WHERE active = CAST(1 AS BIT)""",
    )
    rows = cursor.fetchall()
    return [ListActiveUsersRow(id=r[0], name=r[1], email=r[2]) for r in rows]


@dataclass(frozen=True, slots=True)
class CreateUserRow:
    """Row type for CreateUser query."""

    id: int
    name: str
    email: str | None
    active: bool
    created_at: datetime.datetime


def create_user(conn: pyodbc.Connection, *, id: int, name: str, email: str | None, active: bool) -> CreateUserRow:
    """Execute CreateUser query."""
    cursor = conn.cursor()
    cursor.execute(
        """INSERT INTO users (id, name, email, active)
OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at
VALUES (?, ?, ?, ?)""",
        (id, name, email, active),
    )
    row = cursor.fetchone()
    if row is None:
        raise ScytheNoRowsError("CreateUser: no rows returned")
    return CreateUserRow(
        id=row[0],
        name=row[1],
        email=row[2],
        active=row[3],
        created_at=row[4],
    )


def update_user_email(conn: pyodbc.Connection, *, email: str | None, id: int) -> None:
    """Execute UpdateUserEmail query."""
    cursor = conn.cursor()
    cursor.execute("""UPDATE users SET email = ? WHERE id = ?""", (email, id))
    conn.commit()


def delete_user(conn: pyodbc.Connection, *, id: int) -> None:
    """Execute DeleteUser query."""
    cursor = conn.cursor()
    cursor.execute("""DELETE FROM users WHERE id = ?""", (id,))
    conn.commit()


@dataclass(frozen=True, slots=True)
class SearchUsersRow:
    """Row type for SearchUsers query."""

    id: int
    name: str
    email: str | None


def search_users(conn: pyodbc.Connection, *, name: str) -> list[SearchUsersRow]:
    """Execute SearchUsers query."""
    cursor = conn.cursor()
    cursor.execute("""SELECT id, name, email FROM users WHERE name LIKE ?""", (name,))
    rows = cursor.fetchall()
    return [SearchUsersRow(id=r[0], name=r[1], email=r[2]) for r in rows]

