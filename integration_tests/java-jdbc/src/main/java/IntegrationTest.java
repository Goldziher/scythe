import generated.Queries;
import generated.Queries.UserStatus;

import java.math.BigDecimal;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.SQLException;

public class IntegrationTest {

    private static int passed = 0;
    private static int failed = 0;

    private static void pass(String name) {
        System.out.println("PASS: " + name);
        passed++;
    }

    private static void fail(String name, Exception e) {
        System.out.println("FAIL: " + name + " - " + e.getMessage());
        failed++;
    }

    private static void fail(String name, String message) {
        System.out.println("FAIL: " + name + " - " + message);
        failed++;
    }

    public static void main(String[] args) throws Exception {
        String databaseUrl = System.getenv("DATABASE_URL");
        if (databaseUrl == null || databaseUrl.isEmpty()) {
            System.err.println("DATABASE_URL environment variable is required");
            System.exit(1);
        }

        // Convert postgres://user:pass@host:port/db to JDBC format
        java.net.URI uri = new java.net.URI(databaseUrl);
        String userInfo = uri.getUserInfo();
        String user = userInfo != null ? userInfo.split(":")[0] : "";
        String password = userInfo != null && userInfo.contains(":") ? userInfo.split(":")[1] : "";
        String jdbcUrl = "jdbc:postgresql://" + uri.getHost() + ":" + uri.getPort() + uri.getPath();

        try (Connection conn = DriverManager.getConnection(jdbcUrl, user, password)) {
            runMigration(conn);

            testCreateUser(conn);
            testGetUserById(conn);
            testUpdateUserEmail(conn);
            testCreateOrder(conn);
            testGetOrdersByUser(conn);
            testGetOrderTotal(conn);
            testListActiveUsers(conn);
            testGetUserOrders(conn);
            testCountUsersByStatus(conn);
            testSearchUsers(conn);
            testGetUserProfileNullable(conn);
            testRoundTripUserAddress(conn);
            testListParams(conn);
            testDeleteOrdersByUser(conn);
            testDeleteUser(conn);
        }

        System.out.println();
        System.out.println("Results: " + passed + " passed, " + failed + " failed");
        if (failed > 0) {
            System.exit(1);
        }
        System.out.println("ALL TESTS PASSED");
    }

    private static void runMigration(Connection conn) throws Exception {
        Path schemaPath = Path.of(System.getProperty("user.dir"))
            .resolve("../sql/pg/schema.sql")
            .normalize();
        String schema = Files.readString(schemaPath);

        String dropSql = """
            DROP TABLE IF EXISTS user_tags CASCADE;
            DROP TABLE IF EXISTS tags CASCADE;
            DROP TABLE IF EXISTS orders CASCADE;
            DROP TABLE IF EXISTS users CASCADE;
            DROP TYPE IF EXISTS user_status CASCADE;
            DROP TYPE IF EXISTS user_address CASCADE;
            """;

        try (var stmt = conn.createStatement()) {
            stmt.execute(dropSql);
            stmt.execute(schema);
        }
    }

    private static int createdUserId;

    private static void testCreateUser(Connection conn) {
        String name = "CreateUser";
        try {
            var user = Queries.createUser(conn, "Alice", "alice@example.com", UserStatus.ACTIVE);
            if (user == null) {
                fail(name, "returned null");
                return;
            }
            if (!"Alice".equals(user.name())) {
                fail(name, "expected name Alice, got " + user.name());
                return;
            }
            if (!"alice@example.com".equals(user.email())) {
                fail(name, "expected email alice@example.com, got " + user.email());
                return;
            }
            createdUserId = user.id();
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testGetUserById(Connection conn) {
        String name = "GetUserById";
        try {
            var user = Queries.getUserById(conn, createdUserId);
            if (user == null) {
                fail(name, "returned null");
                return;
            }
            if (!"Alice".equals(user.name())) {
                fail(name, "expected name Alice, got " + user.name());
                return;
            }
            if (user.id() != createdUserId) {
                fail(name, "expected id " + createdUserId + ", got " + user.id());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testUpdateUserEmail(Connection conn) {
        String name = "UpdateUserEmail";
        try {
            Queries.updateUserEmail(conn, "alice-updated@example.com", createdUserId);
            var user = Queries.getUserById(conn, createdUserId);
            if (user == null) {
                fail(name, "user not found after update");
                return;
            }
            if (!"alice-updated@example.com".equals(user.email())) {
                fail(name, "expected updated email, got " + user.email());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testCreateOrder(Connection conn) {
        String name = "CreateOrder";
        try {
            var order = Queries.createOrder(conn, createdUserId, new BigDecimal("99.99"), "Test order");
            if (order == null) {
                fail(name, "returned null");
                return;
            }
            if (order.user_id() != createdUserId) {
                fail(name, "expected user_id " + createdUserId + ", got " + order.user_id());
                return;
            }
            if (order.total().compareTo(new BigDecimal("99.99")) != 0) {
                fail(name, "expected total 99.99, got " + order.total());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testGetOrdersByUser(Connection conn) {
        String name = "GetOrdersByUser";
        try {
            var orders = Queries.getOrdersByUser(conn, createdUserId);
            if (orders.size() != 1) {
                fail(name, "expected 1 order, got " + orders.size());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testGetOrderTotal(Connection conn) {
        String name = "GetOrderTotal";
        try {
            var result = Queries.getOrderTotal(conn, createdUserId);
            if (result == null || result.total_sum() == null) {
                fail(name, "returned null");
                return;
            }
            if (result.total_sum().compareTo(new BigDecimal("99.99")) != 0) {
                fail(name, "expected total_sum 99.99, got " + result.total_sum());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testListActiveUsers(Connection conn) {
        String name = "ListActiveUsers";
        try {
            var users = Queries.listActiveUsers(conn, UserStatus.ACTIVE);
            if (users.isEmpty()) {
                fail(name, "expected at least 1 active user");
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testGetUserOrders(Connection conn) {
        String name = "GetUserOrders";
        try {
            var results = Queries.getUserOrders(conn, UserStatus.ACTIVE);
            if (results.isEmpty()) {
                fail(name, "expected at least 1 result");
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testCountUsersByStatus(Connection conn) {
        String name = "CountUsersByStatus";
        try {
            var result = Queries.countUsersByStatus(conn, UserStatus.ACTIVE);
            if (result == null) {
                fail(name, "returned null");
                return;
            }
            if (result.user_count() < 1) {
                fail(name, "expected count >= 1, got " + result.user_count());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testSearchUsers(Connection conn) {
        String name = "SearchUsers";
        try {
            var users = Queries.searchUsers(conn, "%Alice%");
            if (users.isEmpty()) {
                fail(name, "expected at least 1 user matching Alice");
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    // board #197: a nullable enum and a nullable composite column, each
    // observed both present and as SQL NULL. Seeded via raw SQL because a
    // composite VALUES literal is outside this generator's parameter-binding
    // surface -- the point is the *read* path, which runs through generated
    // code (Queries.getUserProfile).
    private static void testGetUserProfileNullable(Connection conn) {
        String name = "GetUserProfile";
        try {
            int presentId;
            int absentId;
            try (var stmt = conn.createStatement();
                 var rs = stmt.executeQuery(
                     "INSERT INTO users (name, email, status, secondary_status, address) "
                     + "VALUES ('Carol', 'carol@example.com', 'active', 'inactive', "
                     + "ROW('1 Main St', 'Springfield', '12345')) RETURNING id")) {
                rs.next();
                presentId = rs.getInt(1);
            }
            try (var stmt = conn.createStatement();
                 var rs = stmt.executeQuery(
                     "INSERT INTO users (name, email, status, secondary_status, address) "
                     + "VALUES ('Dave', 'dave@example.com', 'active', NULL, NULL) RETURNING id")) {
                rs.next();
                absentId = rs.getInt(1);
            }

            var profile = Queries.getUserProfile(conn, presentId);
            // Fails if a nullable enum reader zero-decodes instead of returning the value.
            if (profile.secondary_status() != UserStatus.INACTIVE) {
                fail(name, "expected secondary_status INACTIVE, got " + profile.secondary_status());
                return;
            }
            // Fails if a nullable composite reader throws or returns null/zero fields on a present value.
            if (profile.address() == null) {
                fail(name, "expected address to be present");
                return;
            }
            if (!"1 Main St".equals(profile.address().street())) {
                fail(name, "expected address.street '1 Main St', got " + profile.address().street());
                return;
            }
            if (!"Springfield".equals(profile.address().city())) {
                fail(name, "expected address.city 'Springfield', got " + profile.address().city());
                return;
            }
            if (!"12345".equals(profile.address().zip())) {
                fail(name, "expected address.zip '12345', got " + profile.address().zip());
                return;
            }

            var nullProfile = Queries.getUserProfile(conn, absentId);
            // Fails if a nullable enum reader decodes SQL NULL as a zero/empty variant instead of null.
            if (nullProfile.secondary_status() != null) {
                fail(name, "expected secondary_status null, got " + nullProfile.secondary_status());
                return;
            }
            // Fails if a nullable composite reader decodes SQL NULL as a non-null all-default record.
            if (nullProfile.address() != null) {
                fail(name, "expected address null, got " + nullProfile.address());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testListParams(Connection conn) {
        String name = "ListParams";
        try {
            var userIds = Queries.listUserIdsByStatuses(conn, java.util.List.of(UserStatus.ACTIVE, UserStatus.BANNED))
                .stream().map(Queries.ListUserIdsByStatusesRow::id).toList();
            var byIds = Queries.listUserIdsByIds(conn, userIds)
                .stream().map(Queries.ListUserIdsByIdsRow::id).toList();
            if (userIds.isEmpty() || !userIds.equals(byIds)) {
                fail(name, "int[]/enum[] filter mismatch: " + userIds + " vs " + byIds);
                return;
            }
            if (!Queries.listUserIdsByIds(conn, java.util.List.of()).isEmpty()) {
                fail(name, "empty list matched rows");
                return;
            }
            var bigints = Queries.encodeBigintList(conn, java.util.List.of(1L, -2L, Long.MAX_VALUE)).encoded();
            var texts = Queries.encodeTextList(conn, java.util.Arrays.asList("a\"b", "c\\d", "e,f", "{g}", "NULL", "", " h ", null)).encoded();
            var uuids = Queries.encodeUuidList(conn, java.util.List.of(java.util.UUID.fromString("11111111-1111-1111-1111-111111111111"), java.util.UUID.fromString("22222222-2222-2222-2222-222222222222"))).encoded();
            var statuses = Queries.encodeStatusList(conn, java.util.List.of(UserStatus.ACTIVE, UserStatus.BANNED)).encoded();
            if (!"[1, -2, 9223372036854775807]".equals(bigints)
                    || !"[\"a\\\"b\", \"c\\\\d\", \"e,f\", \"{g}\", \"NULL\", \"\", \" h \", null]".equals(texts)
                    || !"[\"11111111-1111-1111-1111-111111111111\", \"22222222-2222-2222-2222-222222222222\"]".equals(uuids)
                    || !"[\"active\", \"banned\"]".equals(statuses)) {
                fail(name, "list did not round-trip: " + bigints + " " + texts + " " + uuids + " " + statuses);
                return;
            }
            var nullables = Queries.encodeNullableStatusList(conn, java.util.Arrays.asList(UserStatus.ACTIVE, null)).encoded()
                + Queries.encodeNullableBigintList(conn, java.util.Arrays.asList(1L, null)).encoded();
            if (!"[\"active\", null][1, null]".equals(nullables)) {
                fail(name, "NULL elements: " + nullables);
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testRoundTripUserAddress(Connection conn) {
        String name = "RoundTripUserAddress";
        try {
            var address = new Queries.UserAddress("12 \"Main\", Apt \\3", "", "10115");
            var present = Queries.roundTripUserAddress(conn, address);
            if (!address.equals(present.address())) {
                fail(name, "escaped composite did not round-trip: " + present.address());
                return;
            }
            var absent = Queries.roundTripUserAddress(conn, null);
            if (absent.address() != null) {
                fail(name, "whole-composite NULL did not round-trip: " + absent.address());
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }


    private static void testDeleteOrdersByUser(Connection conn) {
        String name = "DeleteOrdersByUser";
        try {
            int count = Queries.deleteOrdersByUser(conn, createdUserId);
            if (count != 1) {
                fail(name, "expected 1 deleted order, got " + count);
                return;
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }

    private static void testDeleteUser(Connection conn) {
        String name = "DeleteUser";
        try {
            Queries.deleteUser(conn, createdUserId);
            // GetUserById is `:one`, so a missing row throws
            // NoSuchElementException rather than returning null.
            try {
                Queries.getUserById(conn, createdUserId);
                fail(name, "expected getUserById to throw after deletion, but it returned a row");
                return;
            } catch (java.util.NoSuchElementException expected) {
                // expected: the user was deleted
            }
            pass(name);
        } catch (Exception e) {
            fail(name, e);
        }
    }
}
