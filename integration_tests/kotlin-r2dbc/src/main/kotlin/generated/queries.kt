// scythe:provenance v=0.23.0 backend=kotlin-r2dbc engine=postgresql schema=sch3:3a8aa4a12a3f0ab7 queries=q1:ff5be7cf0b005711 options=opt1:cbf29ce484222325
package generated

import io.r2dbc.spi.ConnectionFactory
import io.r2dbc.spi.Statement
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.reactive.asFlow
import kotlinx.coroutines.reactive.awaitFirst
import kotlinx.coroutines.reactive.awaitFirstOrNull
import reactor.core.publisher.Flux
import reactor.core.publisher.Mono
import java.math.BigDecimal
import java.time.LocalDate
import java.time.LocalDateTime
import java.time.LocalTime
import java.time.OffsetDateTime
import java.time.OffsetTime
import java.util.UUID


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


enum class RtMood(val value: String) {
    HAPPY("happy"),
    SAD("sad");

    companion object {
        fun fromValue(value: String): RtMood =
            values().firstOrNull { it.value == value }
                ?: throw IllegalArgumentException("Unknown RtMood value: $value")
    }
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
         * ~keep board #196: r2dbc-postgresql has no codec for this composite -- an
         * unregistered `row.get(col, UserAddress::class.java)` is driver-codec-dependent and
         * throws at runtime. Parse the driver's composite text form instead.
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


data class RtPoint(
    val x: Int?,
    val label: String?,
) {
    fun toPgText(): String = listOf(x, label).joinToString(",", "(", ")") { encodeCompositeField(it) }

    companion object {
        private fun encodeCompositeField(value: Any?): String {
            if (value == null) return ""
            val raw = value.toString()
            val quote = raw.isEmpty() || raw.any { it in charArrayOf('(', ')', ',', '"', '\\') } || raw != raw.trim()
            if (!quote) return raw
            return "\"" + raw.replace("\\", "\\\\").replace("\"", "\"\"") + "\""
        }

        /**
         * ~keep board #196: r2dbc-postgresql has no codec for this composite -- an
         * unregistered `row.get(col, RtPoint::class.java)` is driver-codec-dependent and
         * throws at runtime. Parse the driver's composite text form instead.
         */
        fun fromText(text: String?): RtPoint? {
            if (text == null) {
                return null
            }
            val f = parseCompositeFields(text)
            return RtPoint(
                f[0]?.let { value -> value.toInt() },
                f[1]?.let { value -> value },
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


data class ListUserIdsByIdsRow(
    val id: Int,
)


data class ListUserIdsByStatusesRow(
    val id: Int,
)


data class EncodeBigintListRow(
    val encoded: String?,
)


data class EncodeTextListRow(
    val encoded: String?,
)


data class EncodeUuidListRow(
    val encoded: String?,
)


data class EncodeStatusListRow(
    val encoded: String?,
)


data class EncodeNullableBigintListRow(
    val encoded: String?,
)


data class EncodeNullableTextListRow(
    val encoded: String?,
)


data class EncodeNullableStatusListRow(
    val encoded: String?,
)


data class CreateOrderRow(
    val id: Int,
    val user_id: Int,
    val total: java.math.BigDecimal,
    val notes: String?,
    val created_at: java.time.OffsetDateTime,
)


data class GetOrdersByUserRow(
    val id: Int,
    val total: java.math.BigDecimal,
    val notes: String?,
    val created_at: java.time.OffsetDateTime,
)


data class GetOrderTotalRow(
    val total_sum: java.math.BigDecimal?,
)


data class GetOrderWeightTotalRow(
    val weight_total: Double?,
)


data class GetUserByIdRow(
    val id: Int,
    val name: String,
    val email: String?,
    val status: UserStatus,
    val created_at: java.time.OffsetDateTime,
)


data class ListActiveUsersRow(
    val id: Int,
    val name: String,
    val email: String?,
)


data class CreateUserRow(
    val id: Int,
    val name: String,
    val email: String?,
    val status: UserStatus,
    val created_at: java.time.OffsetDateTime,
)


data class GetUserOrdersRow(
    val id: Int,
    val name: String,
    val total: java.math.BigDecimal?,
    val notes: String?,
)


data class CountUsersByStatusRow(
    val status: UserStatus,
    val user_count: Long,
)


data class GetUserWithTagsRow(
    val id: Int,
    val name: String,
    val tag_name: String,
)


data class SearchUsersRow(
    val id: Int,
    val name: String,
    val email: String?,
)


data class GetUserProfileRow(
    val id: Int,
    val secondary_status: UserStatus?,
    val address: UserAddress?,
)


data class RoundTripUserAddressRow(
    val address: UserAddress?,
)


data class GetUserAsJsonRow(
    val payload: String?,
)


data class GetUsersAsJsonRow(
    val payload: String?,
)


data class GetUserOrdersAsJsonRow(
    val payload: String?,
)


data class InsertDocRow(
    val id: Int,
    val name: String,
    val doc: String,
    val extra: String?,
    val raw: String?,
    val addr: String?,
    val mood: RtMood?,
    val score: Int?,
)


data class CountDocsNamedRow(
    val total: Long,
)


data class EncodeJsonbListRow(
    val encoded: String?,
)


data class EncodePointListRow(
    val encoded: String?,
)


data class EncodeNullablePointListRow(
    val encoded: String?,
)


data class EncodePrecastMoodListRow(
    val encoded: String?,
)


data class ListDocIdsBySpotsRow(
    val id: Int,
)


class ListParentDocsChildRow

data class ListParentDocsRow(
    val id: Int,
    val name: String,
    val children: MutableList<ListParentDocsChildRow>,
)

private fun bindNullable(stmt: Statement, index: Int, value: Any?, type: Class<*>) {
    if (value == null) {
        stmt.bindNull(index, type)
    } else {
        stmt.bind(index, value)
    }
}

fun listUserIdsByIds(
    cf: ConnectionFactory,
    ids: List<Int>,
): Flow<ListUserIdsByIdsRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT id FROM users WHERE id = ANY(\$1) ORDER BY id")
                stmt.bind(0, ids.toTypedArray())
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            ListUserIdsByIdsRow(
                                id = row.get("id", Int::class.javaObjectType),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


fun listUserIdsByStatuses(
    cf: ConnectionFactory,
    statuses: List<UserStatus>,
): Flow<ListUserIdsByStatusesRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT id FROM users WHERE status = ANY(\$1::text[]::user_status[]) ORDER BY id")
                stmt.bind(0, statuses.map { it.value }.toTypedArray())
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            ListUserIdsByStatusesRow(
                                id = row.get("id", Int::class.javaObjectType),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


suspend fun encodeBigintList(
    cf: ConnectionFactory,
    p1: List<Long>,
): EncodeBigintListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::bigint[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeBigintListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeBigintList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeTextList(
    cf: ConnectionFactory,
    p1: List<String>,
): EncodeTextListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeTextListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeTextList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeUuidList(
    cf: ConnectionFactory,
    p1: List<java.util.UUID>,
): EncodeUuidListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::uuid[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeUuidListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeUuidList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeStatusList(
    cf: ConnectionFactory,
    p1: List<UserStatus>,
): EncodeStatusListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[]::user_status[])::text AS encoded")
        stmt.bind(0, p1.map { it.value }.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeStatusListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeStatusList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeNullableBigintList(
    cf: ConnectionFactory,
    p1: List<Long?>,
): EncodeNullableBigintListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::bigint[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeNullableBigintListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeNullableBigintList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeNullableTextList(
    cf: ConnectionFactory,
    p1: List<String?>,
): EncodeNullableTextListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeNullableTextListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeNullableTextList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeNullableStatusList(
    cf: ConnectionFactory,
    p1: List<UserStatus?>,
): EncodeNullableStatusListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[]::user_status[])::text AS encoded")
        stmt.bind(0, p1.map { it?.value }.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeNullableStatusListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeNullableStatusList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun createOrder(
    cf: ConnectionFactory,
    user_id: Int,
    total: java.math.BigDecimal,
    notes: String?,
): CreateOrderRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("INSERT INTO orders (user_id, total, notes) VALUES (\$1, \$2, \$3) RETURNING id, user_id, total, notes, created_at")
        stmt.bind(0, user_id)
        stmt.bind(1, total)
        bindNullable(stmt, 2, notes, String::class.java)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        CreateOrderRow(
                            id = row.get("id", Int::class.javaObjectType),
                            user_id = row.get("user_id", Int::class.javaObjectType),
                            total = row.get("total", java.math.BigDecimal::class.java),
                            notes = row.get("notes", String::class.java),
                            created_at = row.get("created_at", java.time.OffsetDateTime::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("createOrder: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


fun getOrdersByUser(
    cf: ConnectionFactory,
    user_id: Int,
): Flow<GetOrdersByUserRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT id, total, notes, created_at FROM orders WHERE user_id = \$1 ORDER BY created_at DESC")
                stmt.bind(0, user_id)
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            GetOrdersByUserRow(
                                id = row.get("id", Int::class.javaObjectType),
                                total = row.get("total", java.math.BigDecimal::class.java),
                                notes = row.get("notes", String::class.java),
                                created_at = row.get("created_at", java.time.OffsetDateTime::class.java),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


suspend fun getOrderTotal(
    cf: ConnectionFactory,
    user_id: Int,
): GetOrderTotalRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT SUM(total) AS total_sum FROM orders WHERE user_id = \$1")
        stmt.bind(0, user_id)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetOrderTotalRow(
                            total_sum = row.get("total_sum", java.math.BigDecimal::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getOrderTotal: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun getOrderWeightTotal(
    cf: ConnectionFactory,
    user_id: Int,
): GetOrderWeightTotalRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = \$1")
        stmt.bind(0, user_id)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetOrderWeightTotalRow(
                            weight_total = row.get("weight_total", Double::class.javaObjectType),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getOrderWeightTotal: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun deleteOrdersByUser(
    cf: ConnectionFactory,
    user_id: Int,
): Long {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("DELETE FROM orders WHERE user_id = \$1")
        stmt.bind(0, user_id)
        return Mono
            .from(stmt.execute())
            .flatMap { result -> Mono.from(result.rowsUpdated) }
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun getUserById(
    cf: ConnectionFactory,
    id: Int,
): GetUserByIdRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT id, name, email, status, created_at FROM users WHERE id = \$1")
        stmt.bind(0, id)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetUserByIdRow(
                            id = row.get("id", Int::class.javaObjectType),
                            name = row.get("name", String::class.java),
                            email = row.get("email", String::class.java),
                            status = UserStatus.fromValue(row.get("status", String::class.java)),
                            created_at = row.get("created_at", java.time.OffsetDateTime::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getUserById: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


fun listActiveUsers(
    cf: ConnectionFactory,
    status: UserStatus,
): Flow<ListActiveUsersRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT id, name, email FROM users WHERE status = \$1::user_status")
                stmt.bind(0, status.value)
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            ListActiveUsersRow(
                                id = row.get("id", Int::class.javaObjectType),
                                name = row.get("name", String::class.java),
                                email = row.get("email", String::class.java),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


suspend fun createUser(
    cf: ConnectionFactory,
    name: String,
    email: String?,
    status: UserStatus,
): CreateUserRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("INSERT INTO users (name, email, status) VALUES (\$1, \$2, \$3::user_status) RETURNING id, name, email, status, created_at")
        stmt.bind(0, name)
        bindNullable(stmt, 1, email, String::class.java)
        stmt.bind(2, status.value)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        CreateUserRow(
                            id = row.get("id", Int::class.javaObjectType),
                            name = row.get("name", String::class.java),
                            email = row.get("email", String::class.java),
                            status = UserStatus.fromValue(row.get("status", String::class.java)),
                            created_at = row.get("created_at", java.time.OffsetDateTime::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("createUser: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun updateUserEmail(
    cf: ConnectionFactory,
    email: String?,
    id: Int,
) {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("UPDATE users SET email = \$1 WHERE id = \$2")
        bindNullable(stmt, 0, email, String::class.java)
        stmt.bind(1, id)
        Mono.from(stmt.execute()).flatMap { result -> Mono.from(result.rowsUpdated) }.awaitFirstOrNull()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun deleteUser(
    cf: ConnectionFactory,
    id: Int,
) {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("DELETE FROM users WHERE id = \$1")
        stmt.bind(0, id)
        Mono.from(stmt.execute()).flatMap { result -> Mono.from(result.rowsUpdated) }.awaitFirstOrNull()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


fun getUserOrders(
    cf: ConnectionFactory,
    status: UserStatus,
): Flow<GetUserOrdersRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT u.id, u.name, o.total, o.notes FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE u.status = \$1::user_status")
                stmt.bind(0, status.value)
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            GetUserOrdersRow(
                                id = row.get("id", Int::class.javaObjectType),
                                name = row.get("name", String::class.java),
                                total = row.get("total", java.math.BigDecimal::class.java),
                                notes = row.get("notes", String::class.java),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


suspend fun countUsersByStatus(
    cf: ConnectionFactory,
    status: UserStatus,
): CountUsersByStatusRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = \$1::user_status")
        stmt.bind(0, status.value)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        CountUsersByStatusRow(
                            status = UserStatus.fromValue(row.get("status", String::class.java)),
                            user_count = row.get("user_count", Long::class.javaObjectType),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("countUsersByStatus: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


fun getUserWithTags(
    cf: ConnectionFactory,
    id: Int,
): Flow<GetUserWithTagsRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT u.id, u.name, t.name AS tag_name FROM users u INNER JOIN user_tags ut ON u.id = ut.user_id INNER JOIN tags t ON ut.tag_id = t.id WHERE u.id = \$1")
                stmt.bind(0, id)
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            GetUserWithTagsRow(
                                id = row.get("id", Int::class.javaObjectType),
                                name = row.get("name", String::class.java),
                                tag_name = row.get("tag_name", String::class.java),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


fun searchUsers(
    cf: ConnectionFactory,
    name: String,
): Flow<SearchUsersRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT id, name, email FROM users WHERE name LIKE \$1")
                stmt.bind(0, name)
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            SearchUsersRow(
                                id = row.get("id", Int::class.javaObjectType),
                                name = row.get("name", String::class.java),
                                email = row.get("email", String::class.java),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


suspend fun getUserProfile(
    cf: ConnectionFactory,
    id: Int,
): GetUserProfileRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT id, secondary_status, address FROM users WHERE id = \$1")
        stmt.bind(0, id)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetUserProfileRow(
                            id = row.get("id", Int::class.javaObjectType),
                            secondary_status = row.get("secondary_status", String::class.java)?.let { UserStatus.fromValue(it) },
                            address = UserAddress.fromText(row.get("address", String::class.java)),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getUserProfile: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun roundTripUserAddress(
    cf: ConnectionFactory,
    address: UserAddress?,
): RoundTripUserAddressRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("INSERT INTO users (name, status, address) VALUES ('Composite Parameter Round Trip', 'active', (\$1::text::user_address)) RETURNING address")
        if (address == null) {
            stmt.bindNull(0, String::class.java)
        } else {
            stmt.bind(0, address.toPgText())
        }
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        RoundTripUserAddressRow(
                            address = UserAddress.fromText(row.get("address", String::class.java)),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("roundTripUserAddress: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun getUserAsJson(
    cf: ConnectionFactory,
    id: Int,
): GetUserAsJsonRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = \$1")
        stmt.bind(0, id)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetUserAsJsonRow(
                            payload = row.get("payload", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getUserAsJson: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun getUsersAsJson(cf: ConnectionFactory): GetUsersAsJsonRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u")
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetUsersAsJsonRow(
                            payload = row.get("payload", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getUsersAsJson: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun getUserOrdersAsJson(
    cf: ConnectionFactory,
    id: Int,
): GetUserOrdersAsJsonRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT json_agg(o.* ORDER BY o.id) AS payload FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = \$1 GROUP BY u.id")
        stmt.bind(0, id)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        GetUserOrdersAsJsonRow(
                            payload = row.get("payload", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("getUserOrdersAsJson: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun batchInsertDocNamesBatch(
    cf: ConnectionFactory,
    items: List<String>,
) {
    if (items.isEmpty()) return
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        Mono.from(conn.beginTransaction()).awaitFirstOrNull()
        val stmt = conn.createStatement("INSERT INTO rt_docs (name) VALUES (\$1)")
        var first = true
        for (item in items) {
            if (!first) stmt.add()
            stmt.bind(0, item)
            first = false
        }
        Flux.from(stmt.execute()).concatMap { it.rowsUpdated }.then().awaitFirstOrNull()
        Mono.from(conn.commitTransaction()).awaitFirstOrNull()
    } catch (e: Exception) {
        Mono.from(conn.rollbackTransaction()).awaitFirstOrNull()
        throw e
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


data class BatchInsertDocsBatchParams(
    val name: String,
    val doc: String,
    val extra: String?,
)

suspend fun batchInsertDocsBatch(
    cf: ConnectionFactory,
    items: List<BatchInsertDocsBatchParams>,
) {
    if (items.isEmpty()) return
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        Mono.from(conn.beginTransaction()).awaitFirstOrNull()
        val stmt = conn.createStatement("INSERT INTO rt_docs (name, doc, extra) VALUES (\$1, \$2, \$3)")
        var first = true
        for (item in items) {
            if (!first) stmt.add()
            stmt.bind(0, item.name)
            stmt.bind(1, io.r2dbc.spi.Parameters.`in`(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, item.doc))
            stmt.bind(2, io.r2dbc.spi.Parameters.`in`(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, item.extra))
            first = false
        }
        Flux.from(stmt.execute()).concatMap { it.rowsUpdated }.then().awaitFirstOrNull()
        Mono.from(conn.commitTransaction()).awaitFirstOrNull()
    } catch (e: Exception) {
        Mono.from(conn.rollbackTransaction()).awaitFirstOrNull()
        throw e
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun batchTouchDocsBatch(cf: ConnectionFactory, count: Int) {
    if (count <= 0) return
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        Mono.from(conn.beginTransaction()).awaitFirstOrNull()
        repeat(count) {
            Flux.from(conn.createStatement("UPDATE rt_docs SET score = COALESCE(score, 0) + 1").execute()).concatMap { it.rowsUpdated }.then().awaitFirstOrNull()
        }
        Mono.from(conn.commitTransaction()).awaitFirstOrNull()
    } catch (e: Exception) {
        Mono.from(conn.rollbackTransaction()).awaitFirstOrNull()
        throw e
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun insertDoc(
    cf: ConnectionFactory,
    name: String,
    doc: String,
    extra: String?,
    raw: String?,
    tags: List<String>?,
    addr: String?,
    mood: RtMood?,
    score: Int?,
    parent_id: Int?,
): InsertDocRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("INSERT INTO rt_docs (name, doc, extra, raw, tags, addr, mood, score, parent_id) VALUES (\$1, \$2, \$3, \$4, \$5::text[]::jsonb[], \$6, \$7::rt_mood, \$8, \$9) RETURNING id, name, doc, extra, raw, addr, mood, score")
        stmt.bind(0, name)
        stmt.bind(1, io.r2dbc.spi.Parameters.`in`(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, doc))
        stmt.bind(2, io.r2dbc.spi.Parameters.`in`(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, extra))
        stmt.bind(3, io.r2dbc.spi.Parameters.`in`(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, raw))
        bindNullable(stmt, 4, tags?.toTypedArray(), Array<String>::class.java)
        stmt.bind(5, io.r2dbc.spi.Parameters.`in`(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, addr))
        if (mood == null) {
            stmt.bindNull(6, String::class.java)
        } else {
            stmt.bind(6, mood.value)
        }
        bindNullable(stmt, 7, score, Int::class.javaObjectType)
        bindNullable(stmt, 8, parent_id, Int::class.javaObjectType)
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        InsertDocRow(
                            id = row.get("id", Int::class.javaObjectType),
                            name = row.get("name", String::class.java),
                            doc = row.get("doc", String::class.java),
                            extra = row.get("extra", String::class.java),
                            raw = row.get("raw", String::class.java),
                            addr = row.get("addr", String::class.java),
                            mood = row.get("mood", String::class.java)?.let { RtMood.fromValue(it) },
                            score = row.get("score", Int::class.javaObjectType),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("insertDoc: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun countDocsNamed(
    cf: ConnectionFactory,
    name: String?,
    score: Int?,
    mood: RtMood?,
): CountDocsNamedRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT COUNT(*) AS total FROM rt_docs WHERE (\$1::text IS NULL OR name = \$1) AND (\$2::integer IS NULL OR score = \$2) AND (\$3::rt_mood IS NULL OR mood = \$3::rt_mood)")
        bindNullable(stmt, 0, name, String::class.java)
        bindNullable(stmt, 1, score, Int::class.javaObjectType)
        if (mood == null) {
            stmt.bindNull(2, String::class.java)
        } else {
            stmt.bind(2, mood.value)
        }
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        CountDocsNamedRow(
                            total = row.get("total", Long::class.javaObjectType),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("countDocsNamed: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeJsonbList(
    cf: ConnectionFactory,
    p1: List<String>,
): EncodeJsonbListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[]::jsonb[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeJsonbListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeJsonbList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodePointList(
    cf: ConnectionFactory,
    p1: List<RtPoint>,
): EncodePointListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[]::rt_point[])::text AS encoded")
        stmt.bind(0, p1.map { it.toPgText() }.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodePointListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodePointList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodeNullablePointList(
    cf: ConnectionFactory,
    p1: List<RtPoint?>,
): EncodeNullablePointListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[]::rt_point[])::text AS encoded")
        stmt.bind(0, p1.map { it?.toPgText() }.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodeNullablePointListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodeNullablePointList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun encodePrecastMoodList(
    cf: ConnectionFactory,
    p1: List<String>,
): EncodePrecastMoodListRow {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT to_jsonb(\$1::text[]::rt_mood[])::text AS encoded")
        stmt.bind(0, p1.toTypedArray())
        return Mono
            .from(stmt.execute())
            .flatMap { result ->
                Mono.from(
                    result.map { row, _ ->
                        EncodePrecastMoodListRow(
                            encoded = row.get("encoded", String::class.java),
                        )
                    },
                )
            }
            .switchIfEmpty(Mono.error(java.util.NoSuchElementException("encodePrecastMoodList: no rows returned")))
            .awaitFirst()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


fun listDocIdsBySpots(
    cf: ConnectionFactory,
    spots: List<RtPoint>,
): Flow<ListDocIdsBySpotsRow> =
    Flux
        .usingWhen(
            cf.create(),
            { conn ->
                val stmt = conn.createStatement("SELECT id FROM rt_docs WHERE spot = ANY(\$1::text[]::rt_point[]) ORDER BY id")
                stmt.bind(0, spots.map { it.toPgText() }.toTypedArray())
                Flux
                    .from(stmt.execute())
                    .flatMap { result ->
                        result.map { row, _ ->
                            ListDocIdsBySpotsRow(
                                id = row.get("id", Int::class.javaObjectType),
                            )
                        }
                    }
            },
            { conn -> Mono.from(conn.close()) },
        ).asFlow()


suspend fun setDocSpot(
    cf: ConnectionFactory,
    spot: RtPoint?,
    name: String,
) {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("UPDATE rt_docs SET spot = \$1::text::rt_point WHERE name = \$2")
        if (spot == null) {
            stmt.bindNull(0, String::class.java)
        } else {
            stmt.bind(0, spot.toPgText())
        }
        stmt.bind(1, name)
        Mono.from(stmt.execute()).flatMap { result -> Mono.from(result.rowsUpdated) }.awaitFirstOrNull()
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}


suspend fun listParentDocs(cf: ConnectionFactory): List<ListParentDocsRow> {
    val conn = Mono.from(cf.create()).awaitFirst()
    try {
        val stmt = conn.createStatement("SELECT p.id, p.name FROM rt_docs p JOIN rt_docs c ON c.parent_id = p.id ORDER BY p.id, c.id")
        val rawRows = Flux.from(stmt.execute())
            .flatMap { result ->
                result.map { row, _ ->
                    arrayOf(
                        row.get("id", Int::class.javaObjectType),
                        row.get("name", String::class.java),
                    )
                }
            }
            .collectList().awaitFirst()
        val lookup = LinkedHashMap<Int, ListParentDocsRow>()
        val result = mutableListOf<ListParentDocsRow>()
        for (raw in rawRows) {
            val key = raw[0] as Int
            val child = ListParentDocsChildRow(
            )
            if (lookup.containsKey(key)) {
                lookup[key]!!.children.add(child)
            } else {
                val parent = ListParentDocsRow(
                    id = raw[0] as Int,
                    name = raw[1] as String,
                    children = mutableListOf(child),
                )
                lookup[key] = parent
                result.add(parent)
            }
        }
        return result
    } finally {
        Mono.from(conn.close()).awaitFirstOrNull()
    }
}
