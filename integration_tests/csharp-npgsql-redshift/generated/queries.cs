// scythe:provenance v=0.22.2 backend=csharp-npgsql engine=redshift schema=sch3:a4457eae974a6707 queries=q1:1d594d539783fc08 options=opt1:cbf29ce484222325
#nullable enable

using Npgsql;

public static class Queries {

public record CreateOrderRow(
    int Id,
    int UserId,
    decimal Total,
    string? Notes,
    DateTimeOffset CreatedAt
);

public static async Task<CreateOrderRow> CreateOrder(NpgsqlConnection conn, int user_id, decimal total, string? notes) {
    await using var cmd = new NpgsqlCommand(@"INSERT INTO orders (user_id, total, notes) VALUES (@p1, @p2, @p3) RETURNING id, user_id, total, notes, created_at", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    cmd.Parameters.AddWithValue("p2", total);
    cmd.Parameters.Add((object?)notes is { } bound3 ? new NpgsqlParameter("p3", bound3) : new NpgsqlParameter("p3", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CreateOrder expected exactly one row but found none");
    return new CreateOrderRow(
        reader.GetInt32(0),
        reader.GetInt32(1),
        reader.GetDecimal(2),
        reader.IsDBNull(3) ? null : reader.GetString(3),
        reader.GetFieldValue<DateTimeOffset>(4)
    );
}

public record GetOrdersByUserRow(
    int Id,
    decimal Total,
    string? Notes,
    DateTimeOffset CreatedAt
);

public static async Task<List<GetOrdersByUserRow>> GetOrdersByUser(NpgsqlConnection conn, int user_id) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, total, notes, created_at FROM orders WHERE user_id = @p1 ORDER BY created_at DESC", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<GetOrdersByUserRow>();
    while (await reader.ReadAsync()) {
        results.Add(new GetOrdersByUserRow(
            reader.GetInt32(0),
            reader.GetDecimal(1),
            reader.IsDBNull(2) ? null : reader.GetString(2),
            reader.GetFieldValue<DateTimeOffset>(3)
        ));
    }
    return results;
}

public record GetOrderTotalRow(
    decimal? TotalSum
);

public static async Task<GetOrderTotalRow> GetOrderTotal(NpgsqlConnection conn, int user_id) {
    await using var cmd = new NpgsqlCommand(@"SELECT SUM(total) AS total_sum FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetOrderTotal expected exactly one row but found none");
    return new GetOrderTotalRow(
        reader.IsDBNull(0) ? null : reader.GetDecimal(0)
    );
}

public static async Task<int> DeleteOrdersByUser(NpgsqlConnection conn, int user_id) {
    await using var cmd = new NpgsqlCommand(@"DELETE FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    return await cmd.ExecuteNonQueryAsync();
}

public record GetUserByIdRow(
    int Id,
    string Name,
    string? Email,
    string Status,
    DateTimeOffset CreatedAt
);

public static async Task<GetUserByIdRow> GetUserById(NpgsqlConnection conn, int id) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, name, email, status, created_at FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserById expected exactly one row but found none");
    return new GetUserByIdRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        reader.GetString(3),
        reader.GetFieldValue<DateTimeOffset>(4)
    );
}

public record ListActiveUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<ListActiveUsersRow>> ListActiveUsers(NpgsqlConnection conn, string status) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, name, email FROM users WHERE status = @p1", conn);
    cmd.Parameters.AddWithValue("p1", status);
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

public record CreateUserRow(
    int Id,
    string Name,
    string? Email,
    string Status,
    DateTimeOffset CreatedAt
);

public static async Task<CreateUserRow> CreateUser(NpgsqlConnection conn, string name, string? email, string status) {
    await using var cmd = new NpgsqlCommand(@"INSERT INTO users (name, email, status) VALUES (@p1, @p2, @p3) RETURNING id, name, email, status, created_at", conn);
    cmd.Parameters.AddWithValue("p1", name);
    cmd.Parameters.Add((object?)email is { } bound2 ? new NpgsqlParameter("p2", bound2) : new NpgsqlParameter("p2", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.AddWithValue("p3", status);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CreateUser expected exactly one row but found none");
    return new CreateUserRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        reader.GetString(3),
        reader.GetFieldValue<DateTimeOffset>(4)
    );
}

public static async Task UpdateUserEmail(NpgsqlConnection conn, string? email, int id) {
    await using var cmd = new NpgsqlCommand(@"UPDATE users SET email = @p1 WHERE id = @p2", conn);
    cmd.Parameters.Add((object?)email is { } bound1 ? new NpgsqlParameter("p1", bound1) : new NpgsqlParameter("p1", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.AddWithValue("p2", id);
    await cmd.ExecuteNonQueryAsync();
}

public static async Task DeleteUser(NpgsqlConnection conn, int id) {
    await using var cmd = new NpgsqlCommand(@"DELETE FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await cmd.ExecuteNonQueryAsync();
}

public record SearchUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<SearchUsersRow>> SearchUsers(NpgsqlConnection conn, string status) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, name, email FROM users WHERE status = @p1 ORDER BY name", conn);
    cmd.Parameters.AddWithValue("p1", status);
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
