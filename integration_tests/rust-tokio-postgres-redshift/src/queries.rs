// scythe:provenance v=0.22.2 backend=rust-tokio-postgres engine=redshift schema=sch3:a4457eae974a6707 queries=q1:1d594d539783fc08 options=opt1:cbf29ce484222325
#![allow(dead_code, unused_imports, clippy::needless_question_mark, clippy::redundant_closure)]

#[derive(Debug, Clone)]
pub struct CreateOrderRow {
    pub id: i32,
    pub user_id: i32,
    pub total: rust_decimal::Decimal,
    pub notes: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl CreateOrderRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            user_id: row.get("user_id"),
            total: row.get("total"),
            notes: row.get("notes"),
            created_at: row.get("created_at"),
        }
    }
}

pub async fn create_order(
    client: &(impl tokio_postgres::GenericClient + Sync),
    user_id: i32,
    total: &rust_decimal::Decimal,
    notes: Option<&str>,
) -> Result<CreateOrderRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"INSERT INTO orders (user_id, total, notes)
VALUES ($1, $2, $3)
RETURNING id, user_id, total, notes, created_at"#,
            &[&user_id, &total, &notes],
        )
        .await?;
    Ok(CreateOrderRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct GetOrdersByUserRow {
    pub id: i32,
    pub total: rust_decimal::Decimal,
    pub notes: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl GetOrdersByUserRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            total: row.get("total"),
            notes: row.get("notes"),
            created_at: row.get("created_at"),
        }
    }
}

pub async fn get_orders_by_user(
    client: &(impl tokio_postgres::GenericClient + Sync),
    user_id: i32,
) -> Result<Vec<GetOrdersByUserRow>, tokio_postgres::Error> {
    let rows = client
        .query(
            r#"SELECT id, total, notes, created_at FROM orders WHERE user_id = $1 ORDER BY created_at DESC"#,
            &[&user_id],
        )
        .await?;
    Ok(rows.iter().map(GetOrdersByUserRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct GetOrderTotalRow {
    pub total_sum: Option<rust_decimal::Decimal>,
}

impl GetOrderTotalRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            total_sum: row.get("total_sum"),
        }
    }
}

pub async fn get_order_total(
    client: &(impl tokio_postgres::GenericClient + Sync),
    user_id: i32,
) -> Result<GetOrderTotalRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT SUM(total) AS total_sum FROM orders WHERE user_id = $1"#,
            &[&user_id],
        )
        .await?;
    Ok(GetOrderTotalRow::from_row(&row))
}

pub async fn delete_orders_by_user(
    client: &(impl tokio_postgres::GenericClient + Sync),
    user_id: i32,
) -> Result<u64, tokio_postgres::Error> {
    let rows_affected = client
        .execute(r#"DELETE FROM orders WHERE user_id = $1"#, &[&user_id])
        .await?;
    Ok(rows_affected)
}

#[derive(Debug, Clone)]
pub struct GetUserByIdRow {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
    pub status: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl GetUserByIdRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            name: row.get("name"),
            email: row.get("email"),
            status: row.get("status"),
            created_at: row.get("created_at"),
        }
    }
}

pub async fn get_user_by_id(
    client: &(impl tokio_postgres::GenericClient + Sync),
    id: i32,
) -> Result<GetUserByIdRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT id, name, email, status, created_at
FROM users
WHERE id = $1"#,
            &[&id],
        )
        .await?;
    Ok(GetUserByIdRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct ListActiveUsersRow {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
}

impl ListActiveUsersRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            name: row.get("name"),
            email: row.get("email"),
        }
    }
}

pub async fn list_active_users(
    client: &(impl tokio_postgres::GenericClient + Sync),
    status: &str,
) -> Result<Vec<ListActiveUsersRow>, tokio_postgres::Error> {
    let rows = client
        .query(
            r#"SELECT id, name, email
FROM users
WHERE status = $1"#,
            &[&status],
        )
        .await?;
    Ok(rows.iter().map(ListActiveUsersRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct CreateUserRow {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
    pub status: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl CreateUserRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            name: row.get("name"),
            email: row.get("email"),
            status: row.get("status"),
            created_at: row.get("created_at"),
        }
    }
}

pub async fn create_user(
    client: &(impl tokio_postgres::GenericClient + Sync),
    name: &str,
    email: Option<&str>,
    status: &str,
) -> Result<CreateUserRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"INSERT INTO users (name, email, status)
VALUES ($1, $2, $3)
RETURNING id, name, email, status, created_at"#,
            &[&name, &email, &status],
        )
        .await?;
    Ok(CreateUserRow::from_row(&row))
}

pub async fn update_user_email(
    client: &(impl tokio_postgres::GenericClient + Sync),
    email: Option<&str>,
    id: i32,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(r#"UPDATE users SET email = $1 WHERE id = $2"#, &[&email, &id])
        .await?;
    Ok(())
}

pub async fn delete_user(
    client: &(impl tokio_postgres::GenericClient + Sync),
    id: i32,
) -> Result<(), tokio_postgres::Error> {
    client.execute(r#"DELETE FROM users WHERE id = $1"#, &[&id]).await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SearchUsersRow {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
}

impl SearchUsersRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            name: row.get("name"),
            email: row.get("email"),
        }
    }
}

pub async fn search_users(
    client: &(impl tokio_postgres::GenericClient + Sync),
    status: &str,
) -> Result<Vec<SearchUsersRow>, tokio_postgres::Error> {
    let rows = client
        .query(
            r#"SELECT id, name, email
FROM users
WHERE status = $1
ORDER BY name"#,
            &[&status],
        )
        .await?;
    Ok(rows.iter().map(SearchUsersRow::from_row).collect())
}
