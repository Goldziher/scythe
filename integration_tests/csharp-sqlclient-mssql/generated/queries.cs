// scythe:provenance v=0.22.2 backend=csharp-sqlclient engine=mssql schema=sch3:f761f948742217a4 queries=q1:e28b6d666ef6b1da options=opt1:cbf29ce484222325
#nullable enable

using Microsoft.Data.SqlClient;

public static class Queries {

public record CreateOrderRow(
    int Id,
    int UserId,
    decimal Total,
    string? Notes,
    DateTime CreatedAt
);

public static async Task<CreateOrderRow> CreateOrder(SqlConnection conn, int id, int user_id, decimal total, string? notes) {
    await using var cmd = new SqlCommand(@"INSERT INTO orders (id, user_id, total, notes) OUTPUT INSERTED.id, INSERTED.user_id, INSERTED.total, INSERTED.notes, INSERTED.created_at VALUES (@p1, @p2, @p3, @p4)", conn);
    cmd.Parameters.AddWithValue("p1", id);
    cmd.Parameters.AddWithValue("p2", user_id);
    cmd.Parameters.AddWithValue("p3", total);
    cmd.Parameters.AddWithValue("p4", notes);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CreateOrder expected exactly one row but found none");
    return new CreateOrderRow(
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

public static async Task<List<GetOrdersByUserRow>> GetOrdersByUser(SqlConnection conn, int user_id) {
    await using var cmd = new SqlCommand(@"SELECT id, total, notes, created_at FROM orders WHERE user_id = @p1 ORDER BY created_at DESC", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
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

public static async Task<GetOrderTotalRow> GetOrderTotal(SqlConnection conn, int user_id) {
    await using var cmd = new SqlCommand(@"SELECT SUM(total) AS total_sum FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetOrderTotal expected exactly one row but found none");
    return new GetOrderTotalRow(
        reader.IsDBNull(0) ? null : reader.GetDecimal(0)
    );
}

public static async Task<int> DeleteOrdersByUser(SqlConnection conn, int user_id) {
    await using var cmd = new SqlCommand(@"DELETE FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    return await cmd.ExecuteNonQueryAsync();
}

public record GetUserByIdRow(
    int Id,
    string Name,
    string? Email,
    bool Active,
    DateTime CreatedAt
);

public static async Task<GetUserByIdRow> GetUserById(SqlConnection conn, int id) {
    await using var cmd = new SqlCommand(@"SELECT id, name, email, active, created_at FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserById expected exactly one row but found none");
    return new GetUserByIdRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        reader.GetBoolean(3),
        reader.GetDateTime(4)
    );
}

public record ListActiveUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<ListActiveUsersRow>> ListActiveUsers(SqlConnection conn) {
    await using var cmd = new SqlCommand(@"SELECT id, name, email FROM users WHERE active = CAST(1 AS BIT)", conn);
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
    bool Active,
    DateTime CreatedAt
);

public static async Task<CreateUserRow> CreateUser(SqlConnection conn, int id, string name, string? email, bool active) {
    await using var cmd = new SqlCommand(@"INSERT INTO users (id, name, email, active) OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at VALUES (@p1, @p2, @p3, @p4)", conn);
    cmd.Parameters.AddWithValue("p1", id);
    cmd.Parameters.AddWithValue("p2", name);
    cmd.Parameters.AddWithValue("p3", email);
    cmd.Parameters.AddWithValue("p4", active);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CreateUser expected exactly one row but found none");
    return new CreateUserRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        reader.GetBoolean(3),
        reader.GetDateTime(4)
    );
}

public static async Task UpdateUserEmail(SqlConnection conn, string? email, int id) {
    await using var cmd = new SqlCommand(@"UPDATE users SET email = @p1 WHERE id = @p2", conn);
    cmd.Parameters.AddWithValue("p1", email);
    cmd.Parameters.AddWithValue("p2", id);
    await cmd.ExecuteNonQueryAsync();
}

public static async Task DeleteUser(SqlConnection conn, int id) {
    await using var cmd = new SqlCommand(@"DELETE FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await cmd.ExecuteNonQueryAsync();
}

public record SearchUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<SearchUsersRow>> SearchUsers(SqlConnection conn, string name) {
    await using var cmd = new SqlCommand(@"SELECT id, name, email FROM users WHERE name LIKE @p1", conn);
    cmd.Parameters.AddWithValue("p1", name);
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
