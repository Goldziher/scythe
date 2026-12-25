// scythe:provenance v=0.22.2 backend=java-r2dbc engine=postgresql schema=sch3:3a8aa4a12a3f0ab7 queries=q1:ff5be7cf0b005711 options=opt1:cbf29ce484222325
package generated;

import io.r2dbc.spi.ConnectionFactory;
import io.r2dbc.spi.Row;
import io.r2dbc.spi.RowMetadata;
import io.r2dbc.spi.Statement;
import java.math.BigDecimal;
import java.time.LocalDate;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.util.UUID;
import javax.annotation.Nonnull;
import javax.annotation.Nullable;
import reactor.core.publisher.Flux;
import reactor.core.publisher.Mono;

public class Queries {

public enum UserStatus {
    ACTIVE("active"),
    INACTIVE("inactive"),
    BANNED("banned");

    private final String value;
    UserStatus(String value) { this.value = value; }
    public String getValue() { return value; }

    public static UserStatus fromValue(String value) {
        for (UserStatus v : values()) {
            if (v.value.equals(value)) {
                return v;
            }
        }
        throw new IllegalArgumentException("Unknown UserStatus value: " + value);
    }
}

public enum RtMood {
    HAPPY("happy"),
    SAD("sad");

    private final String value;
    RtMood(String value) { this.value = value; }
    public String getValue() { return value; }

    public static RtMood fromValue(String value) {
        for (RtMood v : values()) {
            if (v.value.equals(value)) {
                return v;
            }
        }
        throw new IllegalArgumentException("Unknown RtMood value: " + value);
    }
}

public record UserAddress(@Nullable String street, @Nullable String city, @Nullable String zip) {

    /**
     * ~keep board #196: r2dbc-postgresql has no codec for this composite -- an unregistered
     * `row.get(col, UserAddress.class)` is driver-codec-dependent and throws at runtime, the
     * same problem an enum column has. Parse the driver's text form instead.
     */
    public static UserAddress fromText(String text) {
        if (text == null) {
            return null;
        }
        java.util.List<String> f = parseCompositeFields(text);
        return new UserAddress(
            f.get(0) == null ? null : f.get(0),
            f.get(1) == null ? null : f.get(1),
            f.get(2) == null ? null : f.get(2)
        );
    }

    public String toPgText() {
        return java.util.stream.Stream.of(street, city, zip).map(UserAddress::encodeCompositeField).collect(java.util.stream.Collectors.joining(",", "(", ")"));
    }

    private static String encodeCompositeField(Object value) {
        if (value == null) return "";
        String raw = String.valueOf(value);
        boolean quote = raw.isEmpty() || raw.indexOf('(') >= 0 || raw.indexOf(')') >= 0 || raw.indexOf(',') >= 0 || raw.indexOf('"') >= 0 || raw.indexOf('\\') >= 0 || !raw.equals(raw.strip());
        if (!quote) return raw;
        return "\"" + raw.replace("\\", "\\\\").replace("\"", "\"\"") + "\"";
    }

    /**
     * ~keep Splits a PostgreSQL composite's text form ("(a,b,c)") into its raw field tokens,
     * honoring its escaping rules: an empty unquoted field is SQL NULL (returned as `null`); a
     * field needing quoting (containing a comma, paren, quote, backslash, or leading/trailing
     * space, or the empty string) is wrapped in double quotes with `"` and `\` backslash-escaped
     * inside; every other field is unquoted and taken literally. A nested composite's own
     * "(x,y)" text form always contains parens, so it always comes back quoted here, ready for
     * that type's own `fromText` to parse recursively.
     */
    private static java.util.List<String> parseCompositeFields(String text) {
        java.util.List<String> fields = new java.util.ArrayList<>();
        String inner = text.substring(1, text.length() - 1);
        int i = 0;
        int n = inner.length();
        while (true) {
            StringBuilder field = new StringBuilder();
            boolean isNull = false;
            if (i < n && inner.charAt(i) == '"') {
                i++;
                while (i < n) {
                    char c = inner.charAt(i);
                    if (c == '\\' && i + 1 < n) {
                        field.append(inner.charAt(i + 1));
                        i += 2;
                    } else if (c == '"' && i + 1 < n && inner.charAt(i + 1) == '"') {
                        field.append('"');
                        i += 2;
                    } else if (c == '"') {
                        i++;
                        break;
                    } else {
                        field.append(c);
                        i++;
                    }
                }
            } else {
                int start = i;
                while (i < n && inner.charAt(i) != ',') {
                    i++;
                }
                field.append(inner, start, i);
                isNull = field.length() == 0;
            }
            fields.add(isNull ? null : field.toString());
            if (i < n && inner.charAt(i) == ',') {
                i++;
                continue;
            }
            break;
        }
        return fields;
    }
}

public record RtPoint(@Nullable Integer x, @Nullable String label) {

    /**
     * ~keep board #196: r2dbc-postgresql has no codec for this composite -- an unregistered
     * `row.get(col, RtPoint.class)` is driver-codec-dependent and throws at runtime, the
     * same problem an enum column has. Parse the driver's text form instead.
     */
    public static RtPoint fromText(String text) {
        if (text == null) {
            return null;
        }
        java.util.List<String> f = parseCompositeFields(text);
        return new RtPoint(
            f.get(0) == null ? null : Integer.parseInt(f.get(0)),
            f.get(1) == null ? null : f.get(1)
        );
    }

    public String toPgText() {
        return java.util.stream.Stream.of(x, label).map(RtPoint::encodeCompositeField).collect(java.util.stream.Collectors.joining(",", "(", ")"));
    }

    private static String encodeCompositeField(Object value) {
        if (value == null) return "";
        String raw = String.valueOf(value);
        boolean quote = raw.isEmpty() || raw.indexOf('(') >= 0 || raw.indexOf(')') >= 0 || raw.indexOf(',') >= 0 || raw.indexOf('"') >= 0 || raw.indexOf('\\') >= 0 || !raw.equals(raw.strip());
        if (!quote) return raw;
        return "\"" + raw.replace("\\", "\\\\").replace("\"", "\"\"") + "\"";
    }

    /**
     * ~keep Splits a PostgreSQL composite's text form ("(a,b,c)") into its raw field tokens,
     * honoring its escaping rules: an empty unquoted field is SQL NULL (returned as `null`); a
     * field needing quoting (containing a comma, paren, quote, backslash, or leading/trailing
     * space, or the empty string) is wrapped in double quotes with `"` and `\` backslash-escaped
     * inside; every other field is unquoted and taken literally. A nested composite's own
     * "(x,y)" text form always contains parens, so it always comes back quoted here, ready for
     * that type's own `fromText` to parse recursively.
     */
    private static java.util.List<String> parseCompositeFields(String text) {
        java.util.List<String> fields = new java.util.ArrayList<>();
        String inner = text.substring(1, text.length() - 1);
        int i = 0;
        int n = inner.length();
        while (true) {
            StringBuilder field = new StringBuilder();
            boolean isNull = false;
            if (i < n && inner.charAt(i) == '"') {
                i++;
                while (i < n) {
                    char c = inner.charAt(i);
                    if (c == '\\' && i + 1 < n) {
                        field.append(inner.charAt(i + 1));
                        i += 2;
                    } else if (c == '"' && i + 1 < n && inner.charAt(i + 1) == '"') {
                        field.append('"');
                        i += 2;
                    } else if (c == '"') {
                        i++;
                        break;
                    } else {
                        field.append(c);
                        i++;
                    }
                }
            } else {
                int start = i;
                while (i < n && inner.charAt(i) != ',') {
                    i++;
                }
                field.append(inner, start, i);
                isNull = field.length() == 0;
            }
            fields.add(isNull ? null : field.toString());
            if (i < n && inner.charAt(i) == ',') {
                i++;
                continue;
            }
            break;
        }
        return fields;
    }
}

public record ListUserIdsByIdsRow(
    int id
) {}

public record ListUserIdsByStatusesRow(
    int id
) {}

public record EncodeBigintListRow(
    @Nullable String encoded
) {}

public record EncodeTextListRow(
    @Nullable String encoded
) {}

public record EncodeUuidListRow(
    @Nullable String encoded
) {}

public record EncodeStatusListRow(
    @Nullable String encoded
) {}

public record EncodeNullableBigintListRow(
    @Nullable String encoded
) {}

public record EncodeNullableTextListRow(
    @Nullable String encoded
) {}

public record EncodeNullableStatusListRow(
    @Nullable String encoded
) {}

public record CreateOrderRow(
    int id,
    int user_id,
    java.math.BigDecimal total,
    @Nullable String notes,
    java.time.OffsetDateTime created_at
) {}

public record GetOrdersByUserRow(
    int id,
    java.math.BigDecimal total,
    @Nullable String notes,
    java.time.OffsetDateTime created_at
) {}

public record GetOrderTotalRow(
    @Nullable java.math.BigDecimal total_sum
) {}

public record GetOrderWeightTotalRow(
    @Nullable Double weight_total
) {}

public record GetUserByIdRow(
    int id,
    String name,
    @Nullable String email,
    UserStatus status,
    java.time.OffsetDateTime created_at
) {}

public record ListActiveUsersRow(
    int id,
    String name,
    @Nullable String email
) {}

public record CreateUserRow(
    int id,
    String name,
    @Nullable String email,
    UserStatus status,
    java.time.OffsetDateTime created_at
) {}

public record GetUserOrdersRow(
    int id,
    String name,
    @Nullable java.math.BigDecimal total,
    @Nullable String notes
) {}

public record CountUsersByStatusRow(
    UserStatus status,
    long user_count
) {}

public record GetUserWithTagsRow(
    int id,
    String name,
    String tag_name
) {}

public record SearchUsersRow(
    int id,
    String name,
    @Nullable String email
) {}

public record GetUserProfileRow(
    int id,
    @Nullable UserStatus secondary_status,
    @Nullable UserAddress address
) {}

public record RoundTripUserAddressRow(
    @Nullable UserAddress address
) {}

public record GetUserAsJsonRow(
    @Nullable String payload
) {}

public record GetUsersAsJsonRow(
    @Nullable String payload
) {}

public record GetUserOrdersAsJsonRow(
    @Nullable String payload
) {}

public record InsertDocRow(
    int id,
    String name,
    String doc,
    @Nullable String extra,
    @Nullable String raw,
    @Nullable String addr,
    @Nullable RtMood mood,
    @Nullable Integer score
) {}

public record CountDocsNamedRow(
    long total
) {}

public record EncodeJsonbListRow(
    @Nullable String encoded
) {}

public record EncodePointListRow(
    @Nullable String encoded
) {}

public record EncodeNullablePointListRow(
    @Nullable String encoded
) {}

public record EncodePrecastMoodListRow(
    @Nullable String encoded
) {}

public record ListDocIdsBySpotsRow(
    int id
) {}

public record ListParentDocsChildRow(
) {}

public record ListParentDocsRow(
    int id,
    String name,
    java.util.List<ListParentDocsChildRow> children
) {}

    private static void bindNullable(Statement stmt, int index, Object value, Class<?> type) {
        if (value == null) {
            stmt.bindNull(index, type);
        } else {
            stmt.bind(index, value);
        }
    }

public static Flux<ListUserIdsByIdsRow> listUserIdsByIds(ConnectionFactory cf, @Nonnull java.util.List<Integer> ids) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT id FROM users WHERE id = ANY($1) ORDER BY id");
            stmt.bind(0, ids.toArray(Integer[]::new));
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new ListUserIdsByIdsRow(
                        row.get("id", Integer.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<ListUserIdsByStatusesRow> listUserIdsByStatuses(ConnectionFactory cf, @Nonnull java.util.List<UserStatus> statuses) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT id FROM users WHERE status = ANY($1::text[]::user_status[]) ORDER BY id");
            stmt.bind(0, statuses.stream().map(v -> v == null ? null : v.getValue()).toArray(String[]::new));
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new ListUserIdsByStatusesRow(
                        row.get("id", Integer.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeBigintListRow> encodeBigintList(ConnectionFactory cf, @Nonnull java.util.List<Long> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::bigint[])::text AS encoded");
            stmt.bind(0, p1.toArray(Long[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeBigintListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeBigintList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeTextListRow> encodeTextList(ConnectionFactory cf, @Nonnull java.util.List<String> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[])::text AS encoded");
            stmt.bind(0, p1.toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeTextListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeTextList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeUuidListRow> encodeUuidList(ConnectionFactory cf, @Nonnull java.util.List<java.util.UUID> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::uuid[])::text AS encoded");
            stmt.bind(0, p1.toArray(java.util.UUID[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeUuidListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeUuidList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeStatusListRow> encodeStatusList(ConnectionFactory cf, @Nonnull java.util.List<UserStatus> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[]::user_status[])::text AS encoded");
            stmt.bind(0, p1.stream().map(v -> v == null ? null : v.getValue()).toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeStatusListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeStatusList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeNullableBigintListRow> encodeNullableBigintList(ConnectionFactory cf, @Nonnull java.util.List<Long> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::bigint[])::text AS encoded");
            stmt.bind(0, p1.toArray(Long[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeNullableBigintListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeNullableBigintList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeNullableTextListRow> encodeNullableTextList(ConnectionFactory cf, @Nonnull java.util.List<String> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[])::text AS encoded");
            stmt.bind(0, p1.toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeNullableTextListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeNullableTextList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeNullableStatusListRow> encodeNullableStatusList(ConnectionFactory cf, @Nonnull java.util.List<UserStatus> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[]::user_status[])::text AS encoded");
            stmt.bind(0, p1.stream().map(v -> v == null ? null : v.getValue()).toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeNullableStatusListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeNullableStatusList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<CreateOrderRow> createOrder(ConnectionFactory cf, int user_id, @Nonnull java.math.BigDecimal total, @Nullable String notes) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("INSERT INTO orders (user_id, total, notes) VALUES ($1, $2, $3) RETURNING id, user_id, total, notes, created_at");
            stmt.bind(0, user_id);
            stmt.bind(1, total);
            bindNullable(stmt, 2, notes, String.class);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new CreateOrderRow(
                        row.get("id", Integer.class),
                        row.get("user_id", Integer.class),
                        row.get("total", java.math.BigDecimal.class),
                        row.get("notes", String.class),
                        row.get("created_at", java.time.OffsetDateTime.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("createOrder: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<GetOrdersByUserRow> getOrdersByUser(ConnectionFactory cf, int user_id) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT id, total, notes, created_at FROM orders WHERE user_id = $1 ORDER BY created_at DESC");
            stmt.bind(0, user_id);
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new GetOrdersByUserRow(
                        row.get("id", Integer.class),
                        row.get("total", java.math.BigDecimal.class),
                        row.get("notes", String.class),
                        row.get("created_at", java.time.OffsetDateTime.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetOrderTotalRow> getOrderTotal(ConnectionFactory cf, int user_id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT SUM(total) AS total_sum FROM orders WHERE user_id = $1");
            stmt.bind(0, user_id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetOrderTotalRow(
                        row.get("total_sum", java.math.BigDecimal.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getOrderTotal: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetOrderWeightTotalRow> getOrderWeightTotal(ConnectionFactory cf, int user_id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = $1");
            stmt.bind(0, user_id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetOrderWeightTotalRow(
                        row.get("weight_total", Double.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getOrderWeightTotal: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<Long> deleteOrdersByUser(ConnectionFactory cf, int user_id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("DELETE FROM orders WHERE user_id = $1");
            stmt.bind(0, user_id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.getRowsUpdated()));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetUserByIdRow> getUserById(ConnectionFactory cf, int id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT id, name, email, status, created_at FROM users WHERE id = $1");
            stmt.bind(0, id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetUserByIdRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("email", String.class),
                        UserStatus.fromValue(row.get("status", String.class)),
                        row.get("created_at", java.time.OffsetDateTime.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getUserById: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<ListActiveUsersRow> listActiveUsers(ConnectionFactory cf, @Nonnull UserStatus status) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT id, name, email FROM users WHERE status = $1::user_status");
            stmt.bind(0, status.getValue());
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new ListActiveUsersRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("email", String.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<CreateUserRow> createUser(ConnectionFactory cf, @Nonnull String name, @Nullable String email, @Nonnull UserStatus status) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("INSERT INTO users (name, email, status) VALUES ($1, $2, $3::user_status) RETURNING id, name, email, status, created_at");
            stmt.bind(0, name);
            bindNullable(stmt, 1, email, String.class);
            stmt.bind(2, status.getValue());
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new CreateUserRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("email", String.class),
                        UserStatus.fromValue(row.get("status", String.class)),
                        row.get("created_at", java.time.OffsetDateTime.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("createUser: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<Void> updateUserEmail(ConnectionFactory cf, @Nullable String email, int id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("UPDATE users SET email = $1 WHERE id = $2");
            bindNullable(stmt, 0, email, String.class);
            stmt.bind(1, id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.getRowsUpdated()))
                .then();
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<Void> deleteUser(ConnectionFactory cf, int id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("DELETE FROM users WHERE id = $1");
            stmt.bind(0, id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.getRowsUpdated()))
                .then();
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<GetUserOrdersRow> getUserOrders(ConnectionFactory cf, @Nonnull UserStatus status) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT u.id, u.name, o.total, o.notes FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE u.status = $1::user_status");
            stmt.bind(0, status.getValue());
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new GetUserOrdersRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("total", java.math.BigDecimal.class),
                        row.get("notes", String.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<CountUsersByStatusRow> countUsersByStatus(ConnectionFactory cf, @Nonnull UserStatus status) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = $1::user_status");
            stmt.bind(0, status.getValue());
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new CountUsersByStatusRow(
                        UserStatus.fromValue(row.get("status", String.class)),
                        row.get("user_count", Long.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("countUsersByStatus: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<GetUserWithTagsRow> getUserWithTags(ConnectionFactory cf, int id) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT u.id, u.name, t.name AS tag_name FROM users u INNER JOIN user_tags ut ON u.id = ut.user_id INNER JOIN tags t ON ut.tag_id = t.id WHERE u.id = $1");
            stmt.bind(0, id);
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new GetUserWithTagsRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("tag_name", String.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<SearchUsersRow> searchUsers(ConnectionFactory cf, @Nonnull String name) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT id, name, email FROM users WHERE name LIKE $1");
            stmt.bind(0, name);
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new SearchUsersRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("email", String.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetUserProfileRow> getUserProfile(ConnectionFactory cf, int id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT id, secondary_status, address FROM users WHERE id = $1");
            stmt.bind(0, id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetUserProfileRow(
                        row.get("id", Integer.class),
                        row.get("secondary_status", String.class) == null ? null : UserStatus.fromValue(row.get("secondary_status", String.class)),
                        UserAddress.fromText(row.get("address", String.class))
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getUserProfile: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<RoundTripUserAddressRow> roundTripUserAddress(ConnectionFactory cf, @Nullable UserAddress address) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("INSERT INTO users (name, status, address) VALUES ('Composite Parameter Round Trip', 'active', ($1::text::user_address)) RETURNING address");
            if (address == null) {
                stmt.bindNull(0, String.class);
            } else {
                stmt.bind(0, address.toPgText());
            }
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new RoundTripUserAddressRow(
                        UserAddress.fromText(row.get("address", String.class))
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("roundTripUserAddress: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetUserAsJsonRow> getUserAsJson(ConnectionFactory cf, int id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = $1");
            stmt.bind(0, id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetUserAsJsonRow(
                        row.get("payload", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getUserAsJson: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetUsersAsJsonRow> getUsersAsJson(ConnectionFactory cf) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u");
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetUsersAsJsonRow(
                        row.get("payload", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getUsersAsJson: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<GetUserOrdersAsJsonRow> getUserOrdersAsJson(ConnectionFactory cf, int id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT json_agg(o.* ORDER BY o.id) AS payload FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = $1 GROUP BY u.id");
            stmt.bind(0, id);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new GetUserOrdersAsJsonRow(
                        row.get("payload", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("getUserOrdersAsJson: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<Void> batchInsertDocNamesBatch(ConnectionFactory cf, java.util.List<String> items) {
    if (items.isEmpty()) return Mono.empty();
    return Mono.from(cf.create())
        .flatMap(conn -> {
            return Mono.from(conn.beginTransaction())
                .then(Mono.defer(() -> {
                    var stmt = conn.createStatement("INSERT INTO rt_docs (name) VALUES ($1)");
                    boolean first = true;
                    for (var item : items) {
                        if (!first) stmt.add();
                        stmt.bind(0, item);
                        first = false;
                    }
                    return Flux.from(stmt.execute()).concatMap(result -> result.getRowsUpdated()).then();
                }))
                .then(Mono.from(conn.commitTransaction()))
                .onErrorResume(e -> Mono.from(conn.rollbackTransaction()).then(Mono.error(e)))
                .doFinally(s -> Mono.from(conn.close()).subscribe());
        });
}

public record BatchInsertDocsBatchParams(String name, String doc, String extra) {}

public static Mono<Void> batchInsertDocsBatch(ConnectionFactory cf, java.util.List<BatchInsertDocsBatchParams> items) {
    if (items.isEmpty()) return Mono.empty();
    return Mono.from(cf.create())
        .flatMap(conn -> {
            return Mono.from(conn.beginTransaction())
                .then(Mono.defer(() -> {
                    var stmt = conn.createStatement("INSERT INTO rt_docs (name, doc, extra) VALUES ($1, $2, $3)");
                    boolean first = true;
                    for (var item : items) {
                        if (!first) stmt.add();
                        stmt.bind(0, item.name());
                        stmt.bind(1, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, item.doc()));
                        stmt.bind(2, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, item.extra()));
                        first = false;
                    }
                    return Flux.from(stmt.execute()).concatMap(result -> result.getRowsUpdated()).then();
                }))
                .then(Mono.from(conn.commitTransaction()))
                .onErrorResume(e -> Mono.from(conn.rollbackTransaction()).then(Mono.error(e)))
                .doFinally(s -> Mono.from(conn.close()).subscribe());
        });
}

public static Mono<Void> batchTouchDocsBatch(ConnectionFactory cf, int count) {
    if (count <= 0) return Mono.empty();
    return Mono.from(cf.create())
        .flatMap(conn -> {
            return Mono.from(conn.beginTransaction())
                .then(Mono.defer(() -> {
                    return Flux.range(0, count)
                        .concatMap(i -> Flux.from(conn.createStatement("UPDATE rt_docs SET score = COALESCE(score, 0) + 1").execute())
                            .concatMap(result -> result.getRowsUpdated()))
                        .then();
                }))
                .then(Mono.from(conn.commitTransaction()))
                .onErrorResume(e -> Mono.from(conn.rollbackTransaction()).then(Mono.error(e)))
                .doFinally(s -> Mono.from(conn.close()).subscribe());
        });
}

public static Mono<InsertDocRow> insertDoc(ConnectionFactory cf, @Nonnull String name, @Nonnull String doc, @Nullable String extra, @Nullable String raw, @Nullable java.util.List<String> tags, @Nullable String addr, @Nullable RtMood mood, @Nullable Integer score, @Nullable Integer parent_id) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("INSERT INTO rt_docs (name, doc, extra, raw, tags, addr, mood, score, parent_id) VALUES ($1, $2, $3, $4, $5::text[]::jsonb[], $6, $7::rt_mood, $8, $9) RETURNING id, name, doc, extra, raw, addr, mood, score");
            stmt.bind(0, name);
            stmt.bind(1, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, doc));
            stmt.bind(2, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, extra));
            stmt.bind(3, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, raw));
            bindNullable(stmt, 4, tags == null ? null : tags.toArray(String[]::new), String[].class);
            stmt.bind(5, io.r2dbc.spi.Parameters.in(io.r2dbc.postgresql.codec.PostgresqlObjectId.UNSPECIFIED, addr));
            if (mood == null) {
                stmt.bindNull(6, String.class);
            } else {
                stmt.bind(6, mood.getValue());
            }
            bindNullable(stmt, 7, score, Integer.class);
            bindNullable(stmt, 8, parent_id, Integer.class);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new InsertDocRow(
                        row.get("id", Integer.class),
                        row.get("name", String.class),
                        row.get("doc", String.class),
                        row.get("extra", String.class),
                        row.get("raw", String.class),
                        row.get("addr", String.class),
                        row.get("mood", String.class) == null ? null : RtMood.fromValue(row.get("mood", String.class)),
                        row.get("score", Integer.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("insertDoc: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<CountDocsNamedRow> countDocsNamed(ConnectionFactory cf, @Nullable String name, @Nullable Integer score, @Nullable RtMood mood) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT COUNT(*) AS total FROM rt_docs WHERE ($1::text IS NULL OR name = $1) AND ($2::integer IS NULL OR score = $2) AND ($3::rt_mood IS NULL OR mood = $3::rt_mood)");
            bindNullable(stmt, 0, name, String.class);
            bindNullable(stmt, 1, score, Integer.class);
            if (mood == null) {
                stmt.bindNull(2, String.class);
            } else {
                stmt.bind(2, mood.getValue());
            }
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new CountDocsNamedRow(
                        row.get("total", Long.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("countDocsNamed: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeJsonbListRow> encodeJsonbList(ConnectionFactory cf, @Nonnull java.util.List<String> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[]::jsonb[])::text AS encoded");
            stmt.bind(0, p1.toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeJsonbListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeJsonbList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodePointListRow> encodePointList(ConnectionFactory cf, @Nonnull java.util.List<RtPoint> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[]::rt_point[])::text AS encoded");
            stmt.bind(0, p1.stream().map(v -> v == null ? null : v.toPgText()).toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodePointListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodePointList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodeNullablePointListRow> encodeNullablePointList(ConnectionFactory cf, @Nonnull java.util.List<RtPoint> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[]::rt_point[])::text AS encoded");
            stmt.bind(0, p1.stream().map(v -> v == null ? null : v.toPgText()).toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodeNullablePointListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodeNullablePointList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<EncodePrecastMoodListRow> encodePrecastMoodList(ConnectionFactory cf, @Nonnull java.util.List<String> p1) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("SELECT to_jsonb($1::text[]::rt_mood[])::text AS encoded");
            stmt.bind(0, p1.toArray(String[]::new));
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.map((row, meta) ->
                    new EncodePrecastMoodListRow(
                        row.get("encoded", String.class)
                    ))))
                .switchIfEmpty(Mono.error(new java.util.NoSuchElementException("encodePrecastMoodList: no rows returned")));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Flux<ListDocIdsBySpotsRow> listDocIdsBySpots(ConnectionFactory cf, @Nonnull java.util.List<RtPoint> spots) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT id FROM rt_docs WHERE spot = ANY($1::text[]::rt_point[]) ORDER BY id");
            stmt.bind(0, spots.stream().map(v -> v == null ? null : v.toPgText()).toArray(String[]::new));
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) ->
                    new ListDocIdsBySpotsRow(
                        row.get("id", Integer.class)
                    )));
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<Void> setDocSpot(ConnectionFactory cf, @Nullable RtPoint spot, @Nonnull String name) {
    return Mono.usingWhen(
        Mono.from(cf.create()),
        conn -> {
            var stmt = conn.createStatement("UPDATE rt_docs SET spot = $1::text::rt_point WHERE name = $2");
            if (spot == null) {
                stmt.bindNull(0, String.class);
            } else {
                stmt.bind(0, spot.toPgText());
            }
            stmt.bind(1, name);
            return Mono.from(stmt.execute())
                .flatMap(result -> Mono.from(result.getRowsUpdated()))
                .then();
        },
        conn -> Mono.from(conn.close())
    );
}

public static Mono<java.util.List<ListParentDocsRow>> listParentDocs(ConnectionFactory cf) {
    return Flux.usingWhen(
        cf.create(),
        conn -> {
            var stmt = conn.createStatement("SELECT p.id, p.name FROM rt_docs p JOIN rt_docs c ON c.parent_id = p.id ORDER BY p.id, c.id");
            return Flux.from(stmt.execute())
                .flatMap(result -> result.map((row, meta) -> new Object[]{
                    row.get("id", Integer.class),
                    row.get("name", String.class)
                }));
        },
        conn -> Mono.from(conn.close())
    ).collectList().map(rows -> {
        var lookup = new java.util.LinkedHashMap<Integer, ListParentDocsRow>();
        var result = new java.util.ArrayList<ListParentDocsRow>();
        for (var raw : rows) {
            var key = (Integer) raw[0];
            var child = new ListParentDocsChildRow(
            );
            if (lookup.containsKey(key)) {
                lookup.get(key).children().add(child);
            } else {
                var parent = new ListParentDocsRow(
                    (Integer) raw[0],
                    (String) raw[1],
                    new java.util.ArrayList<>(java.util.List.of(child))
                );
                lookup.put(key, parent);
                result.add(parent);
            }
        }
        return result;
    });
}

}

