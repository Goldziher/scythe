// scythe:provenance v=0.22.2 backend=rust-tokio-postgres engine=postgresql schema=sch3:59e0edaa3ac94824 queries=q1:9ff53cc56b9a2723 options=opt1:cbf29ce484222325
#![allow(dead_code, unused_imports, clippy::needless_question_mark, clippy::redundant_closure)]

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UserStatus {
    #[serde(rename = "active")]
    Active,
    #[serde(rename = "inactive")]
    Inactive,
    #[serde(rename = "banned")]
    Banned,
}

impl std::fmt::Display for UserStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UserStatus::Active => write!(f, "active"),
            UserStatus::Inactive => write!(f, "inactive"),
            UserStatus::Banned => write!(f, "banned"),
        }
    }
}

impl std::str::FromStr for UserStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(UserStatus::Active),
            "inactive" => Ok(UserStatus::Inactive),
            "banned" => Ok(UserStatus::Banned),
            _ => Err(format!("unknown variant: {}", s)),
        }
    }
}

impl<'a> tokio_postgres::types::FromSql<'a> for UserStatus {
    fn from_sql(
        ty: &tokio_postgres::types::Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let s = <&str as tokio_postgres::types::FromSql>::from_sql(ty, raw)?;
        s.parse::<UserStatus>().map_err(|e| e.into())
    }

    fn accepts(ty: &tokio_postgres::types::Type) -> bool {
        ty.name() == "user_status" || <&str as tokio_postgres::types::FromSql>::accepts(ty)
    }
}

impl tokio_postgres::types::ToSql for UserStatus {
    fn to_sql(
        &self,
        ty: &tokio_postgres::types::Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        self.to_string().to_sql(ty, out)
    }

    fn accepts(ty: &tokio_postgres::types::Type) -> bool {
        ty.name() == "user_status" || <String as tokio_postgres::types::ToSql>::accepts(ty)
    }

    tokio_postgres::types::to_sql_checked!();
}

#[derive(Debug, Clone, postgres_types::ToSql, postgres_types::FromSql, serde::Serialize, serde::Deserialize)]
#[postgres(name = "user_address")]
pub struct UserAddress {
    pub street: Option<String>,
    pub city: Option<String>,
    pub zip: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GetUserAsJsonRowPayload {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
    pub status: UserStatus,
    pub secondary_status: Option<UserStatus>,
    pub address: Option<UserAddress>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GetUsersAsJsonRowPayload {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
    pub status: UserStatus,
    pub secondary_status: Option<UserStatus>,
    pub address: Option<UserAddress>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GetUserOrdersAsJsonRowPayload {
    pub id: i32,
    pub user_id: i32,
    pub total: rust_decimal::Decimal,
    pub weight_kg: Option<f64>,
    pub notes: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub struct ListUserIdsByIdsRow {
    pub id: i32,
}

impl ListUserIdsByIdsRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self { id: row.get("id") }
    }
}

pub async fn list_user_ids_by_ids(
    client: &(impl tokio_postgres::GenericClient + Sync),
    ids: &[i32],
) -> Result<Vec<ListUserIdsByIdsRow>, tokio_postgres::Error> {
    let rows = client
        .query(r#"SELECT id FROM users WHERE id = ANY($1) ORDER BY id"#, &[&ids])
        .await?;
    Ok(rows.iter().map(ListUserIdsByIdsRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct ListUserIdsByStatusesRow {
    pub id: i32,
}

impl ListUserIdsByStatusesRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self { id: row.get("id") }
    }
}

pub async fn list_user_ids_by_statuses(
    client: &(impl tokio_postgres::GenericClient + Sync),
    statuses: &[UserStatus],
) -> Result<Vec<ListUserIdsByStatusesRow>, tokio_postgres::Error> {
    let rows = client
        .query(
            r#"SELECT id FROM users WHERE status = ANY($1) ORDER BY id"#,
            &[&statuses],
        )
        .await?;
    Ok(rows.iter().map(ListUserIdsByStatusesRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct EncodeBigintListRow {
    pub encoded: Option<String>,
}

impl EncodeBigintListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_bigint_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[i64],
) -> Result<EncodeBigintListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::bigint[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeBigintListRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct EncodeTextListRow {
    pub encoded: Option<String>,
}

impl EncodeTextListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_text_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[String],
) -> Result<EncodeTextListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::text[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeTextListRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct EncodeUuidListRow {
    pub encoded: Option<String>,
}

impl EncodeUuidListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_uuid_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[uuid::Uuid],
) -> Result<EncodeUuidListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::uuid[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeUuidListRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct EncodeStatusListRow {
    pub encoded: Option<String>,
}

impl EncodeStatusListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_status_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[UserStatus],
) -> Result<EncodeStatusListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::user_status[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeStatusListRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct EncodeNullableBigintListRow {
    pub encoded: Option<String>,
}

impl EncodeNullableBigintListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_nullable_bigint_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[Option<i64>],
) -> Result<EncodeNullableBigintListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::bigint[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeNullableBigintListRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct EncodeNullableTextListRow {
    pub encoded: Option<String>,
}

impl EncodeNullableTextListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_nullable_text_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[Option<String>],
) -> Result<EncodeNullableTextListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::text[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeNullableTextListRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct EncodeNullableStatusListRow {
    pub encoded: Option<String>,
}

impl EncodeNullableStatusListRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            encoded: row.get("encoded"),
        }
    }
}

pub async fn encode_nullable_status_list(
    client: &(impl tokio_postgres::GenericClient + Sync),
    p1: &[Option<UserStatus>],
) -> Result<EncodeNullableStatusListRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT to_jsonb($1::user_status[])::text AS encoded"#, &[&p1])
        .await?;
    Ok(EncodeNullableStatusListRow::from_row(&row))
}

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
    let row = client.query_one(r#"INSERT INTO orders (user_id, total, notes) VALUES ($1, $2, $3) RETURNING id, user_id, total, notes, created_at"#, &[&user_id, &total, &notes]).await?;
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

#[derive(Debug, Clone)]
pub struct GetOrderWeightTotalRow {
    pub weight_total: Option<f64>,
}

impl GetOrderWeightTotalRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            weight_total: row.get("weight_total"),
        }
    }
}

pub async fn get_order_weight_total(
    client: &(impl tokio_postgres::GenericClient + Sync),
    user_id: i32,
) -> Result<GetOrderWeightTotalRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = $1"#,
            &[&user_id],
        )
        .await?;
    Ok(GetOrderWeightTotalRow::from_row(&row))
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
    pub status: UserStatus,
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
            r#"SELECT id, name, email, status, created_at FROM users WHERE id = $1"#,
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
    status: &UserStatus,
) -> Result<Vec<ListActiveUsersRow>, tokio_postgres::Error> {
    let rows = client
        .query(r#"SELECT id, name, email FROM users WHERE status = $1"#, &[&status])
        .await?;
    Ok(rows.iter().map(ListActiveUsersRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct CreateUserRow {
    pub id: i32,
    pub name: String,
    pub email: Option<String>,
    pub status: UserStatus,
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
    status: &UserStatus,
) -> Result<CreateUserRow, tokio_postgres::Error> {
    let row = client.query_one(r#"INSERT INTO users (name, email, status) VALUES ($1, $2, $3) RETURNING id, name, email, status, created_at"#, &[&name, &email, &status]).await?;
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
pub struct GetUserOrdersRow {
    pub id: i32,
    pub name: String,
    pub total: Option<rust_decimal::Decimal>,
    pub notes: Option<String>,
}

impl GetUserOrdersRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            name: row.get("name"),
            total: row.get("total"),
            notes: row.get("notes"),
        }
    }
}

pub async fn get_user_orders(
    client: &(impl tokio_postgres::GenericClient + Sync),
    status: &UserStatus,
) -> Result<Vec<GetUserOrdersRow>, tokio_postgres::Error> {
    let rows = client
        .query(
            r#"SELECT u.id, u.name, o.total, o.notes
FROM users u
LEFT JOIN orders o ON u.id = o.user_id
WHERE u.status = $1"#,
            &[&status],
        )
        .await?;
    Ok(rows.iter().map(GetUserOrdersRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct CountUsersByStatusRow {
    pub status: UserStatus,
    pub user_count: i64,
}

impl CountUsersByStatusRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            status: row.get("status"),
            user_count: row.get("user_count"),
        }
    }
}

pub async fn count_users_by_status(
    client: &(impl tokio_postgres::GenericClient + Sync),
    status: &UserStatus,
) -> Result<CountUsersByStatusRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = $1"#,
            &[&status],
        )
        .await?;
    Ok(CountUsersByStatusRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct GetUserWithTagsRow {
    pub id: i32,
    pub name: String,
    pub tag_name: String,
}

impl GetUserWithTagsRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            name: row.get("name"),
            tag_name: row.get("tag_name"),
        }
    }
}

pub async fn get_user_with_tags(
    client: &(impl tokio_postgres::GenericClient + Sync),
    id: i32,
) -> Result<Vec<GetUserWithTagsRow>, tokio_postgres::Error> {
    let rows = client
        .query(
            r#"SELECT u.id, u.name, t.name AS tag_name
FROM users u
INNER JOIN user_tags ut ON u.id = ut.user_id
INNER JOIN tags t ON ut.tag_id = t.id
WHERE u.id = $1"#,
            &[&id],
        )
        .await?;
    Ok(rows.iter().map(GetUserWithTagsRow::from_row).collect())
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
    name: &str,
) -> Result<Vec<SearchUsersRow>, tokio_postgres::Error> {
    let rows = client
        .query(r#"SELECT id, name, email FROM users WHERE name LIKE $1"#, &[&name])
        .await?;
    Ok(rows.iter().map(SearchUsersRow::from_row).collect())
}

#[derive(Debug, Clone)]
pub struct GetUserProfileRow {
    pub id: i32,
    pub secondary_status: Option<UserStatus>,
    pub address: Option<UserAddress>,
}

impl GetUserProfileRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get("id"),
            secondary_status: row.get("secondary_status"),
            address: row.get("address"),
        }
    }
}

pub async fn get_user_profile(
    client: &(impl tokio_postgres::GenericClient + Sync),
    id: i32,
) -> Result<GetUserProfileRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT id, secondary_status, address FROM users WHERE id = $1"#,
            &[&id],
        )
        .await?;
    Ok(GetUserProfileRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct RoundTripUserAddressRow {
    pub address: Option<UserAddress>,
}

impl RoundTripUserAddressRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            address: row.get("address"),
        }
    }
}

pub async fn round_trip_user_address(
    client: &(impl tokio_postgres::GenericClient + Sync),
    address: Option<&UserAddress>,
) -> Result<RoundTripUserAddressRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"INSERT INTO users (name, status, address)
VALUES ('Composite Parameter Round Trip', 'active', ($1::user_address))
RETURNING address"#,
            &[&address],
        )
        .await?;
    Ok(RoundTripUserAddressRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct GetUserAsJsonRow {
    pub payload: Option<postgres_types::Json<GetUserAsJsonRowPayload>>,
}

impl GetUserAsJsonRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            payload: row.get("payload"),
        }
    }
}

pub async fn get_user_as_json(
    client: &(impl tokio_postgres::GenericClient + Sync),
    id: i32,
) -> Result<GetUserAsJsonRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = $1"#,
            &[&id],
        )
        .await?;
    Ok(GetUserAsJsonRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct GetUsersAsJsonRow {
    pub payload: Option<postgres_types::Json<Vec<GetUsersAsJsonRowPayload>>>,
}

impl GetUsersAsJsonRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            payload: row.get("payload"),
        }
    }
}

pub async fn get_users_as_json(
    client: &(impl tokio_postgres::GenericClient + Sync),
) -> Result<GetUsersAsJsonRow, tokio_postgres::Error> {
    let row = client
        .query_one(r#"SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u"#, &[])
        .await?;
    Ok(GetUsersAsJsonRow::from_row(&row))
}

#[derive(Debug, Clone)]
pub struct GetUserOrdersAsJsonRow {
    pub payload: Option<postgres_types::Json<Vec<Option<GetUserOrdersAsJsonRowPayload>>>>,
}

impl GetUserOrdersAsJsonRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            payload: row.get("payload"),
        }
    }
}

pub async fn get_user_orders_as_json(
    client: &(impl tokio_postgres::GenericClient + Sync),
    id: i32,
) -> Result<GetUserOrdersAsJsonRow, tokio_postgres::Error> {
    let row = client
        .query_one(
            r#"SELECT json_agg(o.* ORDER BY o.id) AS payload
FROM users u
LEFT JOIN orders o ON o.user_id = u.id
WHERE u.id = $1
GROUP BY u.id"#,
            &[&id],
        )
        .await?;
    Ok(GetUserOrdersAsJsonRow::from_row(&row))
}
