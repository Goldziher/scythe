// scythe:provenance v=0.22.2 backend=kotlin-exposed engine=postgresql schema=sch3:59e0edaa3ac94824 queries=q1:9ff53cc56b9a2723 options=opt1:cbf29ce484222325
package generated

import org.jetbrains.exposed.v1.core.dao.id.IntIdTable
import org.jetbrains.exposed.v1.core.dao.id.LongIdTable
import org.jetbrains.exposed.v1.core.dao.id.java.UUIDTable
import org.jetbrains.exposed.v1.core.BinaryColumnType
import org.jetbrains.exposed.v1.core.BooleanColumnType
import org.jetbrains.exposed.v1.core.ByteColumnType
import org.jetbrains.exposed.v1.core.DecimalColumnType
import org.jetbrains.exposed.v1.core.IColumnType
import org.jetbrains.exposed.v1.core.DoubleColumnType
import org.jetbrains.exposed.v1.core.FloatColumnType
import org.jetbrains.exposed.v1.core.IntegerColumnType
import org.jetbrains.exposed.v1.core.LongColumnType
import org.jetbrains.exposed.v1.core.ShortColumnType
import org.jetbrains.exposed.v1.core.TextColumnType
import org.jetbrains.exposed.v1.core.java.UUIDColumnType
import org.jetbrains.exposed.v1.javatime.JavaLocalDateColumnType
import org.jetbrains.exposed.v1.javatime.JavaLocalDateTimeColumnType
import org.jetbrains.exposed.v1.javatime.JavaLocalTimeColumnType
import org.jetbrains.exposed.v1.javatime.JavaOffsetDateTimeColumnType
import org.jetbrains.exposed.v1.core.statements.StatementType
import org.jetbrains.exposed.v1.jdbc.transactions.transaction
import org.jetbrains.exposed.v1.core.ColumnType
import org.jetbrains.exposed.v1.core.statements.api.PreparedStatementApi
import org.jetbrains.exposed.v1.jdbc.statements.jdbc.JdbcPreparedStatementImpl


enum class UserStatus(val value: String) {
    ACTIVE("active"),
    INACTIVE("inactive"),
    BANNED("banned");

    companion object {
        fun fromValue(value: String): UserStatus =
            values().firstOrNull { it.value == value }
                ?: throw IllegalArgumentException("Unknown UserStatus value: $value")
    }
}


private fun <T> toPgArray(values: List<T>?, text: (T & Any) -> Any): String? =
    values?.joinToString(",", "{", "}") { value ->
        if (value == null) {
            "NULL"
        } else {
            "\"" + text(value).toString().replace("\\", "\\\\").replace("\"", "\\\"") + "\""
        }
    }

private object PgArrayColumnType : ColumnType<String>() {
    override fun sqlType(): String = "text"

    override fun valueFromDB(value: Any): String = value.toString()

    override fun setParameter(stmt: PreparedStatementApi, index: Int, value: Any?) {
        (stmt as JdbcPreparedStatementImpl).statement.setObject(index, value, java.sql.Types.OTHER)
    }
}

data class ListUserIdsByIdsRow(
    val id: Int,
)


fun listUserIdsByIds(ids: List<Int>): List<ListUserIdsByIdsRow> =
    transaction {
        val result = mutableListOf<ListUserIdsByIdsRow>()
        exec("SELECT id FROM users WHERE id = ANY(?) ORDER BY id", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(ids) { it }), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                result.add(
                    ListUserIdsByIdsRow(
                        id = rs.getInt("id"),
                    ),
                )
            }
        }
        result
    }


data class ListUserIdsByStatusesRow(
    val id: Int,
)


fun listUserIdsByStatuses(statuses: List<UserStatus>): List<ListUserIdsByStatusesRow> =
    transaction {
        val result = mutableListOf<ListUserIdsByStatusesRow>()
        exec("SELECT id FROM users WHERE status = ANY(?::text[]::user_status[]) ORDER BY id", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(statuses) { it.value }), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                result.add(
                    ListUserIdsByStatusesRow(
                        id = rs.getInt("id"),
                    ),
                )
            }
        }
        result
    }


data class EncodeBigintListRow(
    val encoded: String?,
)


fun encodeBigintList(p1: List<Long>): EncodeBigintListRow =
    transaction {
        exec("SELECT to_jsonb(?::bigint[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeBigintListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeBigintList: no rows returned")
    }


data class EncodeTextListRow(
    val encoded: String?,
)


fun encodeTextList(p1: List<String>): EncodeTextListRow =
    transaction {
        exec("SELECT to_jsonb(?::text[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeTextListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeTextList: no rows returned")
    }


data class EncodeUuidListRow(
    val encoded: String?,
)


fun encodeUuidList(p1: List<java.util.UUID>): EncodeUuidListRow =
    transaction {
        exec("SELECT to_jsonb(?::uuid[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeUuidListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeUuidList: no rows returned")
    }


data class EncodeStatusListRow(
    val encoded: String?,
)


fun encodeStatusList(p1: List<UserStatus>): EncodeStatusListRow =
    transaction {
        exec("SELECT to_jsonb(?::text[]::user_status[]::user_status[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it.value }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeStatusListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeStatusList: no rows returned")
    }


data class EncodeNullableBigintListRow(
    val encoded: String?,
)


fun encodeNullableBigintList(p1: List<Long?>): EncodeNullableBigintListRow =
    transaction {
        exec("SELECT to_jsonb(?::bigint[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeNullableBigintListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeNullableBigintList: no rows returned")
    }


data class EncodeNullableTextListRow(
    val encoded: String?,
)


fun encodeNullableTextList(p1: List<String?>): EncodeNullableTextListRow =
    transaction {
        exec("SELECT to_jsonb(?::text[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeNullableTextListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeNullableTextList: no rows returned")
    }


data class EncodeNullableStatusListRow(
    val encoded: String?,
)


fun encodeNullableStatusList(p1: List<UserStatus?>): EncodeNullableStatusListRow =
    transaction {
        exec("SELECT to_jsonb(?::text[]::user_status[]::user_status[])::text AS encoded", listOf<Pair<IColumnType<*>, Any?>>(PgArrayColumnType to toPgArray(p1) { it.value }), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val encodedValue = rs.getString("encoded")
                val encoded = if (rs.wasNull()) null else encodedValue
                EncodeNullableStatusListRow(
                    encoded = encoded,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("encodeNullableStatusList: no rows returned")
    }


data class CreateOrderRow(
    val id: Int,
    val user_id: Int,
    val total: java.math.BigDecimal,
    val notes: String?,
    val created_at: java.time.OffsetDateTime,
)


fun createOrder(user_id: Int, total: java.math.BigDecimal, notes: String?): CreateOrderRow =
    transaction {
        exec("INSERT INTO orders (user_id, total, notes) VALUES (?, ?, ?) RETURNING id, user_id, total, notes, created_at", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to user_id, DecimalColumnType(10, 2) to total, TextColumnType() to notes), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val notesValue = rs.getString("notes")
                val notes = if (rs.wasNull()) null else notesValue
                CreateOrderRow(
                    id = rs.getInt("id"),
                    user_id = rs.getInt("user_id"),
                    total = rs.getBigDecimal("total"),
                    notes = notes,
                    created_at = rs.getObject("created_at", java.time.OffsetDateTime::class.java),
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("createOrder: no rows returned")
    }


data class GetOrdersByUserRow(
    val id: Int,
    val total: java.math.BigDecimal,
    val notes: String?,
    val created_at: java.time.OffsetDateTime,
)


fun getOrdersByUser(user_id: Int): List<GetOrdersByUserRow> =
    transaction {
        val result = mutableListOf<GetOrdersByUserRow>()
        exec("SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to user_id), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                val notesValue = rs.getString("notes")
                val notes = if (rs.wasNull()) null else notesValue
                result.add(
                    GetOrdersByUserRow(
                        id = rs.getInt("id"),
                        total = rs.getBigDecimal("total"),
                        notes = notes,
                        created_at = rs.getObject("created_at", java.time.OffsetDateTime::class.java),
                    ),
                )
            }
        }
        result
    }


data class GetOrderTotalRow(
    val total_sum: java.math.BigDecimal?,
)


fun getOrderTotal(user_id: Int): GetOrderTotalRow =
    transaction {
        exec("SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to user_id), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val total_sumValue = rs.getBigDecimal("total_sum")
                val total_sum = if (rs.wasNull()) null else total_sumValue
                GetOrderTotalRow(
                    total_sum = total_sum,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getOrderTotal: no rows returned")
    }


data class GetOrderWeightTotalRow(
    val weight_total: Double?,
)


fun getOrderWeightTotal(user_id: Int): GetOrderWeightTotalRow =
    transaction {
        exec("SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to user_id), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val weight_totalValue = rs.getDouble("weight_total")
                val weight_total = if (rs.wasNull()) null else weight_totalValue
                GetOrderWeightTotalRow(
                    weight_total = weight_total,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getOrderWeightTotal: no rows returned")
    }


fun deleteOrdersByUser(user_id: Int): Int =
    transaction {
        val stmt = connection.prepareStatement("DELETE FROM orders WHERE user_id = ?", false)
        stmt.fillParameters(listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to user_id))
        stmt.executeUpdate()
    }


data class GetUserByIdRow(
    val id: Int,
    val name: String,
    val email: String?,
    val status: UserStatus,
    val created_at: java.time.OffsetDateTime,
)


fun getUserById(id: Int): GetUserByIdRow =
    transaction {
        exec("SELECT id, name, email, status, created_at FROM users WHERE id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to id), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val emailValue = rs.getString("email")
                val email = if (rs.wasNull()) null else emailValue
                GetUserByIdRow(
                    id = rs.getInt("id"),
                    name = rs.getString("name"),
                    email = email,
                    status = UserStatus.fromValue(rs.getString("status")),
                    created_at = rs.getObject("created_at", java.time.OffsetDateTime::class.java),
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getUserById: no rows returned")
    }


data class ListActiveUsersRow(
    val id: Int,
    val name: String,
    val email: String?,
)


fun listActiveUsers(status: UserStatus): List<ListActiveUsersRow> =
    transaction {
        val result = mutableListOf<ListActiveUsersRow>()
        exec("SELECT id, name, email FROM users WHERE status = ?::user_status", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to status?.value), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                val emailValue = rs.getString("email")
                val email = if (rs.wasNull()) null else emailValue
                result.add(
                    ListActiveUsersRow(
                        id = rs.getInt("id"),
                        name = rs.getString("name"),
                        email = email,
                    ),
                )
            }
        }
        result
    }


data class CreateUserRow(
    val id: Int,
    val name: String,
    val email: String?,
    val status: UserStatus,
    val created_at: java.time.OffsetDateTime,
)


fun createUser(name: String, email: String?, status: UserStatus): CreateUserRow =
    transaction {
        exec("INSERT INTO users (name, email, status) VALUES (?, ?, ?::user_status) RETURNING id, name, email, status, created_at", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to name, TextColumnType() to email, TextColumnType() to status?.value), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val emailValue = rs.getString("email")
                val email = if (rs.wasNull()) null else emailValue
                CreateUserRow(
                    id = rs.getInt("id"),
                    name = rs.getString("name"),
                    email = email,
                    status = UserStatus.fromValue(rs.getString("status")),
                    created_at = rs.getObject("created_at", java.time.OffsetDateTime::class.java),
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("createUser: no rows returned")
    }


fun updateUserEmail(email: String?, id: Int) =
    transaction {
        exec("UPDATE users SET email = ? WHERE id = ?", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to email, IntegerColumnType() to id))
    }


fun deleteUser(id: Int) =
    transaction {
        exec("DELETE FROM users WHERE id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to id))
    }


data class GetUserOrdersRow(
    val id: Int,
    val name: String,
    val total: java.math.BigDecimal?,
    val notes: String?,
)


fun getUserOrders(status: UserStatus): List<GetUserOrdersRow> =
    transaction {
        val result = mutableListOf<GetUserOrdersRow>()
        exec("SELECT u.id, u.name, o.total, o.notes FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE u.status = ?::user_status", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to status?.value), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                val totalValue = rs.getBigDecimal("total")
                val total = if (rs.wasNull()) null else totalValue
                val notesValue = rs.getString("notes")
                val notes = if (rs.wasNull()) null else notesValue
                result.add(
                    GetUserOrdersRow(
                        id = rs.getInt("id"),
                        name = rs.getString("name"),
                        total = total,
                        notes = notes,
                    ),
                )
            }
        }
        result
    }


data class CountUsersByStatusRow(
    val status: UserStatus,
    val user_count: Long,
)


fun countUsersByStatus(status: UserStatus): CountUsersByStatusRow =
    transaction {
        exec("SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = ?::user_status", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to status?.value), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                CountUsersByStatusRow(
                    status = UserStatus.fromValue(rs.getString("status")),
                    user_count = rs.getLong("user_count"),
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("countUsersByStatus: no rows returned")
    }


data class GetUserWithTagsRow(
    val id: Int,
    val name: String,
    val tag_name: String,
)


fun getUserWithTags(id: Int): List<GetUserWithTagsRow> =
    transaction {
        val result = mutableListOf<GetUserWithTagsRow>()
        exec("SELECT u.id, u.name, t.name AS tag_name FROM users u INNER JOIN user_tags ut ON u.id = ut.user_id INNER JOIN tags t ON ut.tag_id = t.id WHERE u.id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to id), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                result.add(
                    GetUserWithTagsRow(
                        id = rs.getInt("id"),
                        name = rs.getString("name"),
                        tag_name = rs.getString("tag_name"),
                    ),
                )
            }
        }
        result
    }


data class SearchUsersRow(
    val id: Int,
    val name: String,
    val email: String?,
)


fun searchUsers(name: String): List<SearchUsersRow> =
    transaction {
        val result = mutableListOf<SearchUsersRow>()
        exec("SELECT id, name, email FROM users WHERE name LIKE ?", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to name), explicitStatementType = StatementType.SELECT) { rs ->
            while (rs.next()) {
                val emailValue = rs.getString("email")
                val email = if (rs.wasNull()) null else emailValue
                result.add(
                    SearchUsersRow(
                        id = rs.getInt("id"),
                        name = rs.getString("name"),
                        email = email,
                    ),
                )
            }
        }
        result
    }


data class UserAddress(
    val street: String?,
    val city: String?,
    val zip: String?,
) {
    fun toPgText(): String = listOf(street, city, zip).joinToString(",", "(", ")") { encodeCompositeField(it) }

    companion object {
        private fun encodeCompositeField(value: Any?): String {
            if (value == null) return ""
            val raw = value.toString()
            val quote = raw.isEmpty() || raw.any { it in charArrayOf('(', ')', ',', '"', '\\') } || raw != raw.trim()
            if (!quote) return raw
            return "\"" + raw.replace("\\", "\\\\").replace("\"", "\"\"") + "\""
        }

        /**
         * ~keep board #196: pgjdbc registers no `getObject(col, UserAddress::class.java)`
         * type map for this composite -- it throws `PSQLException: conversion to
         * class UserAddress` at runtime. Parse the driver's composite text form instead.
         */
        fun fromText(text: String?): UserAddress? {
            if (text == null) {
                return null
            }
            val f = parseCompositeFields(text)
            return UserAddress(
                f[0]?.let { value -> value },
                f[1]?.let { value -> value },
                f[2]?.let { value -> value },
            )
        }

        /**
         * ~keep Splits a PostgreSQL composite's text form ("(a,b,c)") into its raw field tokens,
         * honoring its escaping rules: an empty unquoted field is SQL NULL (returned as `null`);
         * a field needing quoting (containing a comma, paren, quote, backslash, or
         * leading/trailing space, or the empty string) is wrapped in double quotes with `"` and
         * `\` backslash-escaped inside; every other field is unquoted and taken literally. A
         * nested composite's own "(x,y)" text form always contains parens, so it always comes
         * back quoted here, ready for that type's own `fromText` to parse recursively.
         */
        private fun parseCompositeFields(text: String): List<String?> {
            val fields = mutableListOf<String?>()
            val inner = text.substring(1, text.length - 1)
            var i = 0
            val n = inner.length
            while (true) {
                val field = StringBuilder()
                var isNull = false
                if (i < n && inner[i] == '"') {
                    i++
                    while (i < n) {
                        val c = inner[i]
                        if (c == '\\' && i + 1 < n) {
                            field.append(inner[i + 1])
                            i += 2
                        } else if (c == '"' && i + 1 < n && inner[i + 1] == '"') {
                            field.append('"')
                            i += 2
                        } else if (c == '"') {
                            i++
                            break
                        } else {
                            field.append(c)
                            i++
                        }
                    }
                } else {
                    val start = i
                    while (i < n && inner[i] != ',') {
                        i++
                    }
                    field.append(inner, start, i)
                    isNull = field.isEmpty()
                }
                fields.add(if (isNull) null else field.toString())
                if (i < n && inner[i] == ',') {
                    i++
                    continue
                }
                break
            }
            return fields
        }
    }
}


data class GetUserProfileRow(
    val id: Int,
    val secondary_status: UserStatus?,
    val address: UserAddress?,
)


fun getUserProfile(id: Int): GetUserProfileRow =
    transaction {
        exec("SELECT id, secondary_status, address FROM users WHERE id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to id), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val secondary_statusValue = rs.getString("secondary_status")
                val secondary_status = if (secondary_statusValue == null) null else UserStatus.fromValue(secondary_statusValue)
                GetUserProfileRow(
                    id = rs.getInt("id"),
                    secondary_status = secondary_status,
                    address = UserAddress.fromText(rs.getString("address")),
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getUserProfile: no rows returned")
    }


data class RoundTripUserAddressRow(
    val address: UserAddress?,
)


fun roundTripUserAddress(address: UserAddress?): RoundTripUserAddressRow =
    transaction {
        exec("INSERT INTO users (name, status, address) VALUES ('Composite Parameter Round Trip', 'active', (?::text::user_address)) RETURNING address", listOf<Pair<IColumnType<*>, Any?>>(TextColumnType() to address?.toPgText()), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                RoundTripUserAddressRow(
                    address = UserAddress.fromText(rs.getString("address")),
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("roundTripUserAddress: no rows returned")
    }


data class GetUserAsJsonRow(
    val payload: String?,
)


fun getUserAsJson(id: Int): GetUserAsJsonRow =
    transaction {
        exec("SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = ?", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to id), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val payloadValue = rs.getString("payload")
                val payload = if (rs.wasNull()) null else payloadValue
                GetUserAsJsonRow(
                    payload = payload,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getUserAsJson: no rows returned")
    }


data class GetUsersAsJsonRow(
    val payload: String?,
)


fun getUsersAsJson(): GetUsersAsJsonRow =
    transaction {
        exec("SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u", explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val payloadValue = rs.getString("payload")
                val payload = if (rs.wasNull()) null else payloadValue
                GetUsersAsJsonRow(
                    payload = payload,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getUsersAsJson: no rows returned")
    }


data class GetUserOrdersAsJsonRow(
    val payload: String?,
)


fun getUserOrdersAsJson(id: Int): GetUserOrdersAsJsonRow =
    transaction {
        exec("SELECT json_agg(o.* ORDER BY o.id) AS payload FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = ? GROUP BY u.id", listOf<Pair<IColumnType<*>, Any?>>(IntegerColumnType() to id), explicitStatementType = StatementType.SELECT) { rs ->
            if (rs.next()) {
                val payloadValue = rs.getString("payload")
                val payload = if (rs.wasNull()) null else payloadValue
                GetUserOrdersAsJsonRow(
                    payload = payload,
                )
            } else {
                null
            }
        } ?: throw NoSuchElementException("getUserOrdersAsJson: no rows returned")
    }

