// scythe:provenance v=0.21.1 backend=java-jdbc engine=mssql schema=sch2:f761f948742217a4 queries=q1:e28b6d666ef6b1da options=opt1:cbf29ce484222325
package generated;

import java.math.BigDecimal;
import java.sql.*;
import java.time.*;
import java.util.ArrayList;
import java.util.List;
import javax.annotation.Nonnull;
import javax.annotation.Nullable;

public class Queries {

public record CreateOrderRow(
    int id,
    int user_id,
    java.math.BigDecimal total,
    @Nullable String notes,
    java.time.LocalDateTime created_at
) {
    public static CreateOrderRow fromResultSet(ResultSet rs) throws SQLException {
        return new CreateOrderRow(
            rs.getInt("id"),
            rs.getInt("user_id"),
            rs.getBigDecimal("total"),
            rs.getString("notes"),
            rs.getObject("created_at", LocalDateTime.class)
        );
    }
}

public static CreateOrderRow createOrder(Connection conn, int id, int user_id, @Nonnull java.math.BigDecimal total, @Nullable String notes) throws SQLException {
    try (var ps = conn.prepareStatement("INSERT INTO orders (id, user_id, total, notes) OUTPUT INSERTED.id, INSERTED.user_id, INSERTED.total, INSERTED.notes, INSERTED.created_at VALUES (?, ?, ?, ?)")) {
        ps.setInt(1, id);
        ps.setInt(2, user_id);
        ps.setBigDecimal(3, total);
        ps.setString(4, notes);
        try (ResultSet rs = ps.executeQuery()) {
            if (rs.next()) {
                return CreateOrderRow.fromResultSet(rs);
            }
            throw new java.util.NoSuchElementException("createOrder: no rows returned");
        }
    }
}

public record GetOrdersByUserRow(
    int id,
    java.math.BigDecimal total,
    @Nullable String notes,
    java.time.LocalDateTime created_at
) {
    public static GetOrdersByUserRow fromResultSet(ResultSet rs) throws SQLException {
        return new GetOrdersByUserRow(
            rs.getInt("id"),
            rs.getBigDecimal("total"),
            rs.getString("notes"),
            rs.getObject("created_at", LocalDateTime.class)
        );
    }
}

public static List<GetOrdersByUserRow> getOrdersByUser(Connection conn, int user_id) throws SQLException {
    try (var ps = conn.prepareStatement("SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC")) {
        ps.setInt(1, user_id);
        try (ResultSet rs = ps.executeQuery()) {
            List<GetOrdersByUserRow> result = new ArrayList<>();
            while (rs.next()) {
                result.add(GetOrdersByUserRow.fromResultSet(rs));
            }
            return result;
        }
    }
}

public record GetOrderTotalRow(
    @Nullable java.math.BigDecimal total_sum
) {
    public static GetOrderTotalRow fromResultSet(ResultSet rs) throws SQLException {
        return new GetOrderTotalRow(
            rs.getBigDecimal("total_sum")
        );
    }
}

public static GetOrderTotalRow getOrderTotal(Connection conn, int user_id) throws SQLException {
    try (var ps = conn.prepareStatement("SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?")) {
        ps.setInt(1, user_id);
        try (ResultSet rs = ps.executeQuery()) {
            if (rs.next()) {
                return GetOrderTotalRow.fromResultSet(rs);
            }
            throw new java.util.NoSuchElementException("getOrderTotal: no rows returned");
        }
    }
}

public static int deleteOrdersByUser(Connection conn, int user_id) throws SQLException {
    try (var ps = conn.prepareStatement("DELETE FROM orders WHERE user_id = ?")) {
        ps.setInt(1, user_id);
        return ps.executeUpdate();
    }
}

public record GetUserByIdRow(
    int id,
    String name,
    @Nullable String email,
    boolean active,
    java.time.LocalDateTime created_at
) {
    public static GetUserByIdRow fromResultSet(ResultSet rs) throws SQLException {
        return new GetUserByIdRow(
            rs.getInt("id"),
            rs.getString("name"),
            rs.getString("email"),
            rs.getBoolean("active"),
            rs.getObject("created_at", LocalDateTime.class)
        );
    }
}

public static GetUserByIdRow getUserById(Connection conn, int id) throws SQLException {
    try (var ps = conn.prepareStatement("SELECT id, name, email, active, created_at FROM users WHERE id = ?")) {
        ps.setInt(1, id);
        try (ResultSet rs = ps.executeQuery()) {
            if (rs.next()) {
                return GetUserByIdRow.fromResultSet(rs);
            }
            throw new java.util.NoSuchElementException("getUserById: no rows returned");
        }
    }
}

public record ListActiveUsersRow(
    int id,
    String name,
    @Nullable String email
) {
    public static ListActiveUsersRow fromResultSet(ResultSet rs) throws SQLException {
        return new ListActiveUsersRow(
            rs.getInt("id"),
            rs.getString("name"),
            rs.getString("email")
        );
    }
}

public static List<ListActiveUsersRow> listActiveUsers(Connection conn) throws SQLException {
    try (var ps = conn.prepareStatement("SELECT id, name, email FROM users WHERE active = CAST(1 AS BIT)")) {
        try (ResultSet rs = ps.executeQuery()) {
            List<ListActiveUsersRow> result = new ArrayList<>();
            while (rs.next()) {
                result.add(ListActiveUsersRow.fromResultSet(rs));
            }
            return result;
        }
    }
}

public record CreateUserRow(
    int id,
    String name,
    @Nullable String email,
    boolean active,
    java.time.LocalDateTime created_at
) {
    public static CreateUserRow fromResultSet(ResultSet rs) throws SQLException {
        return new CreateUserRow(
            rs.getInt("id"),
            rs.getString("name"),
            rs.getString("email"),
            rs.getBoolean("active"),
            rs.getObject("created_at", LocalDateTime.class)
        );
    }
}

public static CreateUserRow createUser(Connection conn, int id, @Nonnull String name, @Nullable String email, boolean active) throws SQLException {
    try (var ps = conn.prepareStatement("INSERT INTO users (id, name, email, active) OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at VALUES (?, ?, ?, ?)")) {
        ps.setInt(1, id);
        ps.setString(2, name);
        ps.setString(3, email);
        ps.setBoolean(4, active);
        try (ResultSet rs = ps.executeQuery()) {
            if (rs.next()) {
                return CreateUserRow.fromResultSet(rs);
            }
            throw new java.util.NoSuchElementException("createUser: no rows returned");
        }
    }
}

public static void updateUserEmail(Connection conn, @Nullable String email, int id) throws SQLException {
    try (var ps = conn.prepareStatement("UPDATE users SET email = ? WHERE id = ?")) {
        ps.setString(1, email);
        ps.setInt(2, id);
        ps.executeUpdate();
    }
}

public static void deleteUser(Connection conn, int id) throws SQLException {
    try (var ps = conn.prepareStatement("DELETE FROM users WHERE id = ?")) {
        ps.setInt(1, id);
        ps.executeUpdate();
    }
}

public record SearchUsersRow(
    int id,
    String name,
    @Nullable String email
) {
    public static SearchUsersRow fromResultSet(ResultSet rs) throws SQLException {
        return new SearchUsersRow(
            rs.getInt("id"),
            rs.getString("name"),
            rs.getString("email")
        );
    }
}

public static List<SearchUsersRow> searchUsers(Connection conn, @Nonnull String name) throws SQLException {
    try (var ps = conn.prepareStatement("SELECT id, name, email FROM users WHERE name LIKE ?")) {
        ps.setString(1, name);
        try (ResultSet rs = ps.executeQuery()) {
            List<SearchUsersRow> result = new ArrayList<>();
            while (rs.next()) {
                result.add(SearchUsersRow.fromResultSet(rs));
            }
            return result;
        }
    }
}

}

