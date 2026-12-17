// scythe:provenance v=0.22.1 backend=csharp-mysqlconnector engine=mysql schema=sch3:4332a9c33cb39297 queries=q1:f928696deb211f90 options=opt1:cbf29ce484222325
#nullable enable

using MySqlConnector;

public static class Queries {

public enum UsersStatus {
    Active,
    Inactive,
    Banned,
}

public static async Task CreateOrder(MySqlConnection conn, int user_id, decimal total, string? notes) {
    await using var cmd = new MySqlCommand(@"INSERT INTO orders (user_id, total, notes) VALUES (@p1, @p2, @p3)", conn);
    cmd.Parameters.AddWithValue("@p1", user_id);
    cmd.Parameters.AddWithValue("@p2", total);
    cmd.Parameters.AddWithValue("@p3", notes);
    await cmd.ExecuteNonQueryAsync();
}

public record GetLastInsertOrderRow(
    int Id,
    int UserId,
    decimal Total,
    string? Notes,
    DateTime CreatedAt
);

public static async Task<GetLastInsertOrderRow> GetLastInsertOrder(MySqlConnection conn) {
    await using var cmd = new MySqlCommand(@"SELECT id, user_id, total, notes, created_at FROM orders WHERE id = LAST_INSERT_ID()", conn);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetLastInsertOrder expected exactly one row but found none");
    return new GetLastInsertOrderRow(
        reader.GetInt32(0),
        reader.GetInt32(1),
        reader.GetDecimal(2),
        reader.IsDBNull(3) ? null : reader.GetString(3),
        reader.GetDateTime(4)
    );
}

public record GetOrdersByUserRow(
    int Id,
    decimal Total,
    string? Notes,
    DateTime CreatedAt
);

public static async Task<List<GetOrdersByUserRow>> GetOrdersByUser(MySqlConnection conn, int user_id) {
    await using var cmd = new MySqlCommand(@"SELECT id, total, notes, created_at FROM orders WHERE user_id = @p1 ORDER BY created_at DESC", conn);
    cmd.Parameters.AddWithValue("@p1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<GetOrdersByUserRow>();
    while (await reader.ReadAsync()) {
        results.Add(new GetOrdersByUserRow(
            reader.GetInt32(0),
            reader.GetDecimal(1),
            reader.IsDBNull(2) ? null : reader.GetString(2),
            reader.GetDateTime(3)
        ));
    }
    return results;
}

public record GetOrderTotalRow(
    decimal? TotalSum
);

public static async Task<GetOrderTotalRow> GetOrderTotal(MySqlConnection conn, int user_id) {
    await using var cmd = new MySqlCommand(@"SELECT SUM(total) AS total_sum FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("@p1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetOrderTotal expected exactly one row but found none");
    return new GetOrderTotalRow(
        reader.IsDBNull(0) ? null : reader.GetDecimal(0)
    );
}

public static async Task<int> DeleteOrdersByUser(MySqlConnection conn, int user_id) {
    await using var cmd = new MySqlCommand(@"DELETE FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("@p1", user_id);
    return await cmd.ExecuteNonQueryAsync();
}

public record GetUserByIdRow(
    int Id,
    string Name,
    string? Email,
    UsersStatus Status,
    DateTime CreatedAt
);

public static async Task<GetUserByIdRow> GetUserById(MySqlConnection conn, int id) {
    await using var cmd = new MySqlCommand(@"SELECT id, name, email, status, created_at FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("@p1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserById expected exactly one row but found none");
    return new GetUserByIdRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        (Enum.TryParse<UsersStatus>(reader.GetString(3), true, out var enumVal3) ? enumVal3 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(3)}' for UsersStatus")),
        reader.GetDateTime(4)
    );
}

public record ListActiveUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<ListActiveUsersRow>> ListActiveUsers(MySqlConnection conn, UsersStatus status) {
    await using var cmd = new MySqlCommand(@"SELECT id, name, email FROM users WHERE status = @p1", conn);
    cmd.Parameters.AddWithValue("@p1", status.ToString().ToLower());
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<ListActiveUsersRow>();
    while (await reader.ReadAsync()) {
        results.Add(new ListActiveUsersRow(
            reader.GetInt32(0),
            reader.GetString(1),
            reader.IsDBNull(2) ? null : reader.GetString(2)
        ));
    }
    return results;
}

public static async Task CreateUser(MySqlConnection conn, string name, string? email, UsersStatus status) {
    await using var cmd = new MySqlCommand(@"INSERT INTO users (name, email, status) VALUES (@p1, @p2, @p3)", conn);
    cmd.Parameters.AddWithValue("@p1", name);
    cmd.Parameters.AddWithValue("@p2", email);
    cmd.Parameters.AddWithValue("@p3", status.ToString().ToLower());
    await cmd.ExecuteNonQueryAsync();
}

public record GetLastInsertUserRow(
    int Id,
    string Name,
    string? Email,
    UsersStatus Status,
    DateTime CreatedAt
);

public static async Task<GetLastInsertUserRow> GetLastInsertUser(MySqlConnection conn) {
    await using var cmd = new MySqlCommand(@"SELECT id, name, email, status, created_at FROM users WHERE id = LAST_INSERT_ID()", conn);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetLastInsertUser expected exactly one row but found none");
    return new GetLastInsertUserRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        (Enum.TryParse<UsersStatus>(reader.GetString(3), true, out var enumVal3) ? enumVal3 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(3)}' for UsersStatus")),
        reader.GetDateTime(4)
    );
}

public static async Task UpdateUserEmail(MySqlConnection conn, string? email, int id) {
    await using var cmd = new MySqlCommand(@"UPDATE users SET email = @p1 WHERE id = @p2", conn);
    cmd.Parameters.AddWithValue("@p1", email);
    cmd.Parameters.AddWithValue("@p2", id);
    await cmd.ExecuteNonQueryAsync();
}

public static async Task DeleteUser(MySqlConnection conn, int id) {
    await using var cmd = new MySqlCommand(@"DELETE FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("@p1", id);
    await cmd.ExecuteNonQueryAsync();
}

public record SearchUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<SearchUsersRow>> SearchUsers(MySqlConnection conn, string name) {
    await using var cmd = new MySqlCommand(@"SELECT id, name, email FROM users WHERE name LIKE @p1", conn);
    cmd.Parameters.AddWithValue("@p1", name);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<SearchUsersRow>();
    while (await reader.ReadAsync()) {
        results.Add(new SearchUsersRow(
            reader.GetInt32(0),
            reader.GetString(1),
            reader.IsDBNull(2) ? null : reader.GetString(2)
        ));
    }
    return results;
}

}
