// scythe:provenance v=0.23.0 backend=csharp-npgsql engine=postgresql schema=sch3:3a8aa4a12a3f0ab7 queries=q1:ff5be7cf0b005711 options=opt1:cbf29ce484222325
#nullable enable

using Npgsql;

public static class Queries {

public enum UserStatus {
    Active,
    Inactive,
    Banned,
}

public enum RtMood {
    Happy,
    Sad,
}

public record UserAddress(
    string? Street,
    string? City,
    string? Zip
) {
    /// <summary>
    /// ~keep board #220: Npgsql has no binary decoder for this composite unless the
    /// caller registers one with NpgsqlDataSourceBuilder.MapComposite&lt;UserAddress&gt;() --
    /// this generated code cannot do that on the caller's behalf, so it parses the
    /// driver's composite text form instead.
    /// </summary>
    public static UserAddress? FromText(string? text)
    {
        if (text is null)
        {
            return null;
        }
        var f = ParseCompositeFields(text);
        return new UserAddress(
            f[0] is null ? null : f[0],
            f[1] is null ? null : f[1],
            f[2] is null ? null : f[2]
        );
    }

    public string ToPgText()
    {
        return "(" + string.Join(",", new[] { EncodeCompositeField(Street), EncodeCompositeField(City), EncodeCompositeField(Zip) }) + ")";
    }

    private static string EncodeCompositeField(object? value)
    {
        if (value is null) return string.Empty;
        var raw = value is IFormattable formattable
            ? formattable.ToString(null, System.Globalization.CultureInfo.InvariantCulture)
            : value.ToString()!;
        if (raw.Length > 0 && raw.IndexOfAny([',', '(', ')', '"', '\\']) < 0 && raw == raw.Trim()) return raw;
        return "\"" + raw.Replace("\\", "\\\\").Replace("\"", "\"\"") + "\"";
    }

    /// <summary>
    /// ~keep Splits a PostgreSQL composite's text form ("(a,b,c)") into its raw field tokens,
    /// honoring its escaping rules: an empty unquoted field is SQL NULL (returned as null); a
    /// field needing quoting (containing a comma, paren, quote, backslash, or leading/trailing
    /// space, or the empty string) is wrapped in double quotes; every other field is unquoted
    /// and taken literally. A nested composite's own "(x,y)" text form always contains parens,
    /// so it always comes back quoted here, ready for that type's own FromText to parse
    /// recursively.
    ///
    /// Inside a quoted field record_out writes a literal '"' as '""' and a literal '\' as '\\'.
    /// Both spellings must be accepted: reading '""' as "closing quote, then a new field" both
    /// truncates the value and desynchronizes every field after it. Verified against
    /// PostgreSQL 16 -- ROW('he said "hi"', 'back\slash', NULL) renders as
    /// ("he said ""hi""","back\\slash",).
    /// </summary>
    private static List<string?> ParseCompositeFields(string text)
    {
        var fields = new List<string?>();
        var inner = text.Substring(1, text.Length - 2);
        int i = 0;
        int n = inner.Length;
        while (true)
        {
            var field = new System.Text.StringBuilder();
            bool isNull = false;
            if (i < n && inner[i] == '"')
            {
                i++;
                while (i < n)
                {
                    char c = inner[i];
                    if (c == '\\' && i + 1 < n)
                    {
                        field.Append(inner[i + 1]);
                        i += 2;
                    }
                    else if (c == '"' && i + 1 < n && inner[i + 1] == '"')
                    {
                        field.Append('"');
                        i += 2;
                    }
                    else if (c == '"')
                    {
                        i++;
                        break;
                    }
                    else
                    {
                        field.Append(c);
                        i++;
                    }
                }
            }
            else
            {
                int start = i;
                while (i < n && inner[i] != ',')
                {
                    i++;
                }
                field.Append(inner, start, i - start);
                isNull = field.Length == 0;
            }
            fields.Add(isNull ? null : field.ToString());
            if (i < n && inner[i] == ',')
            {
                i++;
                continue;
            }
            break;
        }
        return fields;
    }
}

public record RtPoint(
    int? X,
    string? Label
) {
    /// <summary>
    /// ~keep board #220: Npgsql has no binary decoder for this composite unless the
    /// caller registers one with NpgsqlDataSourceBuilder.MapComposite&lt;RtPoint&gt;() --
    /// this generated code cannot do that on the caller's behalf, so it parses the
    /// driver's composite text form instead.
    /// </summary>
    public static RtPoint? FromText(string? text)
    {
        if (text is null)
        {
            return null;
        }
        var f = ParseCompositeFields(text);
        return new RtPoint(
            f[0] is null ? null : int.Parse(f[0], System.Globalization.CultureInfo.InvariantCulture),
            f[1] is null ? null : f[1]
        );
    }

    public string ToPgText()
    {
        return "(" + string.Join(",", new[] { EncodeCompositeField(X), EncodeCompositeField(Label) }) + ")";
    }

    private static string EncodeCompositeField(object? value)
    {
        if (value is null) return string.Empty;
        var raw = value is IFormattable formattable
            ? formattable.ToString(null, System.Globalization.CultureInfo.InvariantCulture)
            : value.ToString()!;
        if (raw.Length > 0 && raw.IndexOfAny([',', '(', ')', '"', '\\']) < 0 && raw == raw.Trim()) return raw;
        return "\"" + raw.Replace("\\", "\\\\").Replace("\"", "\"\"") + "\"";
    }

    /// <summary>
    /// ~keep Splits a PostgreSQL composite's text form ("(a,b,c)") into its raw field tokens,
    /// honoring its escaping rules: an empty unquoted field is SQL NULL (returned as null); a
    /// field needing quoting (containing a comma, paren, quote, backslash, or leading/trailing
    /// space, or the empty string) is wrapped in double quotes; every other field is unquoted
    /// and taken literally. A nested composite's own "(x,y)" text form always contains parens,
    /// so it always comes back quoted here, ready for that type's own FromText to parse
    /// recursively.
    ///
    /// Inside a quoted field record_out writes a literal '"' as '""' and a literal '\' as '\\'.
    /// Both spellings must be accepted: reading '""' as "closing quote, then a new field" both
    /// truncates the value and desynchronizes every field after it. Verified against
    /// PostgreSQL 16 -- ROW('he said "hi"', 'back\slash', NULL) renders as
    /// ("he said ""hi""","back\\slash",).
    /// </summary>
    private static List<string?> ParseCompositeFields(string text)
    {
        var fields = new List<string?>();
        var inner = text.Substring(1, text.Length - 2);
        int i = 0;
        int n = inner.Length;
        while (true)
        {
            var field = new System.Text.StringBuilder();
            bool isNull = false;
            if (i < n && inner[i] == '"')
            {
                i++;
                while (i < n)
                {
                    char c = inner[i];
                    if (c == '\\' && i + 1 < n)
                    {
                        field.Append(inner[i + 1]);
                        i += 2;
                    }
                    else if (c == '"' && i + 1 < n && inner[i + 1] == '"')
                    {
                        field.Append('"');
                        i += 2;
                    }
                    else if (c == '"')
                    {
                        i++;
                        break;
                    }
                    else
                    {
                        field.Append(c);
                        i++;
                    }
                }
            }
            else
            {
                int start = i;
                while (i < n && inner[i] != ',')
                {
                    i++;
                }
                field.Append(inner, start, i - start);
                isNull = field.Length == 0;
            }
            fields.Add(isNull ? null : field.ToString());
            if (i < n && inner[i] == ',')
            {
                i++;
                continue;
            }
            break;
        }
        return fields;
    }
}

public record ListUserIdsByIdsRow(
    int Id
);

public static async Task<List<ListUserIdsByIdsRow>> ListUserIdsByIds(NpgsqlConnection conn, List<int> ids) {
    await using var cmd = new NpgsqlCommand(@"SELECT id FROM users WHERE id = ANY(@p1) ORDER BY id", conn);
    cmd.Parameters.AddWithValue("p1", ids);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<ListUserIdsByIdsRow>();
    while (await reader.ReadAsync()) {
        results.Add(new ListUserIdsByIdsRow(
            reader.GetInt32(0)
        ));
    }
    return results;
}

public record ListUserIdsByStatusesRow(
    int Id
);

public static async Task<List<ListUserIdsByStatusesRow>> ListUserIdsByStatuses(NpgsqlConnection conn, List<UserStatus> statuses) {
    await using var cmd = new NpgsqlCommand(@"SELECT id FROM users WHERE status = ANY(@p1::text[]::user_status[]) ORDER BY id", conn);
    cmd.Parameters.AddWithValue("p1", statuses.Select(v => v.ToDbValue()).ToList());
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<ListUserIdsByStatusesRow>();
    while (await reader.ReadAsync()) {
        results.Add(new ListUserIdsByStatusesRow(
            reader.GetInt32(0)
        ));
    }
    return results;
}

public record EncodeBigintListRow(
    string? Encoded
);

public static async Task<EncodeBigintListRow> EncodeBigintList(NpgsqlConnection conn, List<long> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::bigint[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeBigintList expected exactly one row but found none");
    return new EncodeBigintListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeTextListRow(
    string? Encoded
);

public static async Task<EncodeTextListRow> EncodeTextList(NpgsqlConnection conn, List<string> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeTextList expected exactly one row but found none");
    return new EncodeTextListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeUuidListRow(
    string? Encoded
);

public static async Task<EncodeUuidListRow> EncodeUuidList(NpgsqlConnection conn, List<Guid> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::uuid[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeUuidList expected exactly one row but found none");
    return new EncodeUuidListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeStatusListRow(
    string? Encoded
);

public static async Task<EncodeStatusListRow> EncodeStatusList(NpgsqlConnection conn, List<UserStatus> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[]::user_status[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1.Select(v => v.ToDbValue()).ToList());
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeStatusList expected exactly one row but found none");
    return new EncodeStatusListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeNullableBigintListRow(
    string? Encoded
);

public static async Task<EncodeNullableBigintListRow> EncodeNullableBigintList(NpgsqlConnection conn, List<long?> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::bigint[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeNullableBigintList expected exactly one row but found none");
    return new EncodeNullableBigintListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeNullableTextListRow(
    string? Encoded
);

public static async Task<EncodeNullableTextListRow> EncodeNullableTextList(NpgsqlConnection conn, List<string?> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeNullableTextList expected exactly one row but found none");
    return new EncodeNullableTextListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeNullableStatusListRow(
    string? Encoded
);

public static async Task<EncodeNullableStatusListRow> EncodeNullableStatusList(NpgsqlConnection conn, List<UserStatus?> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[]::user_status[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1.Select(v => v?.ToDbValue()).ToList());
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeNullableStatusList expected exactly one row but found none");
    return new EncodeNullableStatusListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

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

public record GetOrderWeightTotalRow(
    double? WeightTotal
);

public static async Task<GetOrderWeightTotalRow> GetOrderWeightTotal(NpgsqlConnection conn, int user_id) {
    await using var cmd = new NpgsqlCommand(@"SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetOrderWeightTotal expected exactly one row but found none");
    return new GetOrderWeightTotalRow(
        reader.IsDBNull(0) ? null : reader.GetDouble(0)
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
    UserStatus Status,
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
        (Enum.TryParse<UserStatus>(reader.GetString(3), true, out var enumVal3) ? enumVal3 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(3)}' for UserStatus")),
        reader.GetFieldValue<DateTimeOffset>(4)
    );
}

public record ListActiveUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<ListActiveUsersRow>> ListActiveUsers(NpgsqlConnection conn, UserStatus status) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, name, email FROM users WHERE status = @p1::user_status", conn);
    cmd.Parameters.AddWithValue("p1", status.ToDbValue());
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
    UserStatus Status,
    DateTimeOffset CreatedAt
);

public static async Task<CreateUserRow> CreateUser(NpgsqlConnection conn, string name, string? email, UserStatus status) {
    await using var cmd = new NpgsqlCommand(@"INSERT INTO users (name, email, status) VALUES (@p1, @p2, @p3::user_status) RETURNING id, name, email, status, created_at", conn);
    cmd.Parameters.AddWithValue("p1", name);
    cmd.Parameters.Add((object?)email is { } bound2 ? new NpgsqlParameter("p2", bound2) : new NpgsqlParameter("p2", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.AddWithValue("p3", status.ToDbValue());
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CreateUser expected exactly one row but found none");
    return new CreateUserRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        (Enum.TryParse<UserStatus>(reader.GetString(3), true, out var enumVal3) ? enumVal3 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(3)}' for UserStatus")),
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

public record GetUserOrdersRow(
    int Id,
    string Name,
    decimal? Total,
    string? Notes
);

public static async Task<List<GetUserOrdersRow>> GetUserOrders(NpgsqlConnection conn, UserStatus status) {
    await using var cmd = new NpgsqlCommand(@"SELECT u.id, u.name, o.total, o.notes FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE u.status = @p1::user_status", conn);
    cmd.Parameters.AddWithValue("p1", status.ToDbValue());
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<GetUserOrdersRow>();
    while (await reader.ReadAsync()) {
        results.Add(new GetUserOrdersRow(
            reader.GetInt32(0),
            reader.GetString(1),
            reader.IsDBNull(2) ? null : reader.GetDecimal(2),
            reader.IsDBNull(3) ? null : reader.GetString(3)
        ));
    }
    return results;
}

public record CountUsersByStatusRow(
    UserStatus Status,
    long UserCount
);

public static async Task<CountUsersByStatusRow> CountUsersByStatus(NpgsqlConnection conn, UserStatus status) {
    await using var cmd = new NpgsqlCommand(@"SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = @p1::user_status", conn);
    cmd.Parameters.AddWithValue("p1", status.ToDbValue());
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CountUsersByStatus expected exactly one row but found none");
    return new CountUsersByStatusRow(
        (Enum.TryParse<UserStatus>(reader.GetString(0), true, out var enumVal0) ? enumVal0 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(0)}' for UserStatus")),
        reader.GetInt64(1)
    );
}

public record GetUserWithTagsRow(
    int Id,
    string Name,
    string TagName
);

public static async Task<List<GetUserWithTagsRow>> GetUserWithTags(NpgsqlConnection conn, int id) {
    await using var cmd = new NpgsqlCommand(@"SELECT u.id, u.name, t.name AS tag_name FROM users u INNER JOIN user_tags ut ON u.id = ut.user_id INNER JOIN tags t ON ut.tag_id = t.id WHERE u.id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<GetUserWithTagsRow>();
    while (await reader.ReadAsync()) {
        results.Add(new GetUserWithTagsRow(
            reader.GetInt32(0),
            reader.GetString(1),
            reader.GetString(2)
        ));
    }
    return results;
}

public record SearchUsersRow(
    int Id,
    string Name,
    string? Email
);

public static async Task<List<SearchUsersRow>> SearchUsers(NpgsqlConnection conn, string name) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, name, email FROM users WHERE name LIKE @p1", conn);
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

public record GetUserProfileRow(
    int Id,
    UserStatus? SecondaryStatus,
    UserAddress? Address
);

public static async Task<GetUserProfileRow> GetUserProfile(NpgsqlConnection conn, int id) {
    await using var cmd = new NpgsqlCommand(@"SELECT id, secondary_status, address FROM users WHERE id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    cmd.UnknownResultTypeList = new[] { false, false, true };
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserProfile expected exactly one row but found none");
    return new GetUserProfileRow(
        reader.GetInt32(0),
        reader.IsDBNull(1) ? null : (Enum.TryParse<UserStatus>(reader.GetString(1), true, out var enumVal1) ? enumVal1 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(1)}' for UserStatus")),
        reader.IsDBNull(2) ? null : UserAddress.FromText(reader.GetFieldValue<string>(2))!
    );
}

public record RoundTripUserAddressRow(
    UserAddress? Address
);

public static async Task<RoundTripUserAddressRow> RoundTripUserAddress(NpgsqlConnection conn, UserAddress? address) {
    await using var cmd = new NpgsqlCommand(@"INSERT INTO users (name, status, address) VALUES ('Composite Parameter Round Trip', 'active', (@p1::text::user_address)) RETURNING address", conn);
    cmd.Parameters.Add((object?)address?.ToPgText() is { } bound1 ? new NpgsqlParameter("p1", bound1) : new NpgsqlParameter("p1", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.UnknownResultTypeList = new[] { true };
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("RoundTripUserAddress expected exactly one row but found none");
    return new RoundTripUserAddressRow(
        reader.IsDBNull(0) ? null : UserAddress.FromText(reader.GetFieldValue<string>(0))!
    );
}

public record GetUserAsJsonRow(
    string? Payload
);

public static async Task<GetUserAsJsonRow> GetUserAsJson(NpgsqlConnection conn, int id) {
    await using var cmd = new NpgsqlCommand(@"SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = @p1", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserAsJson expected exactly one row but found none");
    return new GetUserAsJsonRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record GetUsersAsJsonRow(
    string? Payload
);

public static async Task<GetUsersAsJsonRow> GetUsersAsJson(NpgsqlConnection conn) {
    await using var cmd = new NpgsqlCommand(@"SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u", conn);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUsersAsJson expected exactly one row but found none");
    return new GetUsersAsJsonRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record GetUserOrdersAsJsonRow(
    string? Payload
);

public static async Task<GetUserOrdersAsJsonRow> GetUserOrdersAsJson(NpgsqlConnection conn, int id) {
    await using var cmd = new NpgsqlCommand(@"SELECT json_agg(o.* ORDER BY o.id) AS payload FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = @p1 GROUP BY u.id", conn);
    cmd.Parameters.AddWithValue("p1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserOrdersAsJson expected exactly one row but found none");
    return new GetUserOrdersAsJsonRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public static async Task BatchInsertDocNamesBatch(NpgsqlConnection conn, List<string> items) {
    await using var tx = await conn.BeginTransactionAsync();
    try {
        foreach (var item in items) {
            await using var cmd = new NpgsqlCommand(@"INSERT INTO rt_docs (name) VALUES (@p1)", conn, tx);
            cmd.Parameters.AddWithValue("p1", item);
            await cmd.ExecuteNonQueryAsync();
        }
        await tx.CommitAsync();
    } catch {
        await tx.RollbackAsync();
        throw;
    }
}

public record BatchInsertDocsBatchParams(
    string Name,
    string Doc,
    string? Extra
);

public static async Task BatchInsertDocsBatch(NpgsqlConnection conn, List<BatchInsertDocsBatchParams> items) {
    await using var tx = await conn.BeginTransactionAsync();
    try {
        foreach (var item in items) {
            await using var cmd = new NpgsqlCommand(@"INSERT INTO rt_docs (name, doc, extra) VALUES (@p1, @p2, @p3)", conn, tx);
            cmd.Parameters.AddWithValue("p1", item.Name);
            cmd.Parameters.Add(new NpgsqlParameter("p2", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = item.Doc });
            cmd.Parameters.Add(new NpgsqlParameter("p3", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = (object?)item.Extra ?? DBNull.Value });
            await cmd.ExecuteNonQueryAsync();
        }
        await tx.CommitAsync();
    } catch {
        await tx.RollbackAsync();
        throw;
    }
}

public static async Task BatchTouchDocsBatch(NpgsqlConnection conn, int count) {
    await using var tx = await conn.BeginTransactionAsync();
    try {
        for (int i = 0; i < count; i++) {
            await using var cmd = new NpgsqlCommand(@"UPDATE rt_docs SET score = COALESCE(score, 0) + 1", conn, tx);
            await cmd.ExecuteNonQueryAsync();
        }
        await tx.CommitAsync();
    } catch {
        await tx.RollbackAsync();
        throw;
    }
}

public record InsertDocRow(
    int Id,
    string Name,
    string Doc,
    string? Extra,
    string? Raw,
    System.Net.IPAddress? Addr,
    RtMood? Mood,
    int? Score
);

public static async Task<InsertDocRow> InsertDoc(NpgsqlConnection conn, string name, string doc, string? extra, string? raw, List<string>? tags, System.Net.IPAddress? addr, RtMood? mood, int? score, int? parent_id) {
    await using var cmd = new NpgsqlCommand(@"INSERT INTO rt_docs (name, doc, extra, raw, tags, addr, mood, score, parent_id) VALUES (@p1, @p2, @p3, @p4, @p5, @p6, @p7::rt_mood, @p8, @p9) RETURNING id, name, doc, extra, raw, addr, mood, score", conn);
    cmd.Parameters.AddWithValue("p1", name);
    cmd.Parameters.Add(new NpgsqlParameter("p2", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = doc });
    cmd.Parameters.Add(new NpgsqlParameter("p3", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = (object?)extra ?? DBNull.Value });
    cmd.Parameters.Add(new NpgsqlParameter("p4", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = (object?)raw ?? DBNull.Value });
    cmd.Parameters.Add(new NpgsqlParameter("p5", NpgsqlTypes.NpgsqlDbType.Array | NpgsqlTypes.NpgsqlDbType.Jsonb) { Value = (object?)tags ?? DBNull.Value });
    cmd.Parameters.Add((object?)addr is { } bound6 ? new NpgsqlParameter("p6", bound6) : new NpgsqlParameter("p6", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.Add((object?)mood?.ToDbValue() is { } bound7 ? new NpgsqlParameter("p7", bound7) : new NpgsqlParameter("p7", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.Add((object?)score is { } bound8 ? new NpgsqlParameter("p8", bound8) : new NpgsqlParameter("p8", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.Add((object?)parent_id is { } bound9 ? new NpgsqlParameter("p9", bound9) : new NpgsqlParameter("p9", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("InsertDoc expected exactly one row but found none");
    return new InsertDocRow(
        reader.GetInt32(0),
        reader.GetString(1),
        reader.GetString(2),
        reader.IsDBNull(3) ? null : reader.GetString(3),
        reader.IsDBNull(4) ? null : reader.GetString(4),
        reader.IsDBNull(5) ? null : reader.GetFieldValue<System.Net.IPAddress>(5),
        reader.IsDBNull(6) ? null : (Enum.TryParse<RtMood>(reader.GetString(6), true, out var enumVal6) ? enumVal6 : throw new InvalidOperationException($"Invalid enum value '{reader.GetString(6)}' for RtMood")),
        reader.IsDBNull(7) ? null : reader.GetInt32(7)
    );
}

public record CountDocsNamedRow(
    long Total
);

public static async Task<CountDocsNamedRow> CountDocsNamed(NpgsqlConnection conn, string? name, int? score, RtMood? mood) {
    await using var cmd = new NpgsqlCommand(@"SELECT COUNT(*) AS total FROM rt_docs WHERE (@p1::text IS NULL OR name = @p1) AND (@p2::integer IS NULL OR score = @p2) AND (@p3::rt_mood IS NULL OR mood = @p3::rt_mood)", conn);
    cmd.Parameters.Add((object?)name is { } bound1 ? new NpgsqlParameter("p1", bound1) : new NpgsqlParameter("p1", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.Add((object?)score is { } bound2 ? new NpgsqlParameter("p2", bound2) : new NpgsqlParameter("p2", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.Add((object?)mood?.ToDbValue() is { } bound3 ? new NpgsqlParameter("p3", bound3) : new NpgsqlParameter("p3", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("CountDocsNamed expected exactly one row but found none");
    return new CountDocsNamedRow(
        reader.GetInt64(0)
    );
}

public record EncodeJsonbListRow(
    string? Encoded
);

public static async Task<EncodeJsonbListRow> EncodeJsonbList(NpgsqlConnection conn, List<string> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::jsonb[])::text AS encoded", conn);
    cmd.Parameters.Add(new NpgsqlParameter("p1", NpgsqlTypes.NpgsqlDbType.Array | NpgsqlTypes.NpgsqlDbType.Jsonb) { Value = p1 });
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeJsonbList expected exactly one row but found none");
    return new EncodeJsonbListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodePointListRow(
    string? Encoded
);

public static async Task<EncodePointListRow> EncodePointList(NpgsqlConnection conn, List<RtPoint> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[]::rt_point[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1.Select(v => v.ToPgText()).ToList());
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodePointList expected exactly one row but found none");
    return new EncodePointListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodeNullablePointListRow(
    string? Encoded
);

public static async Task<EncodeNullablePointListRow> EncodeNullablePointList(NpgsqlConnection conn, List<RtPoint?> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[]::rt_point[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1.Select(v => v?.ToPgText()).ToList());
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodeNullablePointList expected exactly one row but found none");
    return new EncodeNullablePointListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record EncodePrecastMoodListRow(
    string? Encoded
);

public static async Task<EncodePrecastMoodListRow> EncodePrecastMoodList(NpgsqlConnection conn, List<string> p1) {
    await using var cmd = new NpgsqlCommand(@"SELECT to_jsonb(@p1::text[]::rt_mood[])::text AS encoded", conn);
    cmd.Parameters.AddWithValue("p1", p1);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("EncodePrecastMoodList expected exactly one row but found none");
    return new EncodePrecastMoodListRow(
        reader.IsDBNull(0) ? null : reader.GetString(0)
    );
}

public record ListDocIdsBySpotsRow(
    int Id
);

public static async Task<List<ListDocIdsBySpotsRow>> ListDocIdsBySpots(NpgsqlConnection conn, List<RtPoint> spots) {
    await using var cmd = new NpgsqlCommand(@"SELECT id FROM rt_docs WHERE spot = ANY(@p1::text[]::rt_point[]) ORDER BY id", conn);
    cmd.Parameters.AddWithValue("p1", spots.Select(v => v.ToPgText()).ToList());
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<ListDocIdsBySpotsRow>();
    while (await reader.ReadAsync()) {
        results.Add(new ListDocIdsBySpotsRow(
            reader.GetInt32(0)
        ));
    }
    return results;
}

public static async Task SetDocSpot(NpgsqlConnection conn, RtPoint? spot, string name) {
    await using var cmd = new NpgsqlCommand(@"UPDATE rt_docs SET spot = @p1::text::rt_point WHERE name = @p2", conn);
    cmd.Parameters.Add((object?)spot?.ToPgText() is { } bound1 ? new NpgsqlParameter("p1", bound1) : new NpgsqlParameter("p1", NpgsqlTypes.NpgsqlDbType.Unknown) { Value = DBNull.Value });
    cmd.Parameters.AddWithValue("p2", name);
    await cmd.ExecuteNonQueryAsync();
}

public record ListParentDocsChildRow(
);

public record ListParentDocsRow(
    int Id,
    string Name,
    List<ListParentDocsChildRow> Children
);

public static async Task<List<ListParentDocsRow>> ListParentDocs(NpgsqlConnection conn) {
    await using var cmd = new NpgsqlCommand(@"SELECT p.id, p.name FROM rt_docs p JOIN rt_docs c ON c.parent_id = p.id ORDER BY p.id, c.id", conn);
    await using var reader = await cmd.ExecuteReaderAsync();
    var lookup = new Dictionary<int, ListParentDocsRow>();
    var result = new List<ListParentDocsRow>();
    while (await reader.ReadAsync()) {
        var key = reader.GetInt32(0);
        var child = new ListParentDocsChildRow(
        );
        if (lookup.TryGetValue(key, out var parent)) {
            parent.Children.Add(child);
        } else {
            var newParent = new ListParentDocsRow(
                reader.GetInt32(0),
                reader.GetString(1),
                new List<ListParentDocsChildRow> { child }
            );
            lookup[key] = newParent;
            result.Add(newParent);
        }
    }
    return result;
}

}

public static class UserStatusExtensions {
    public static string ToDbValue(this Queries.UserStatus value) => value switch {
        Queries.UserStatus.Active => "active",
        Queries.UserStatus.Inactive => "inactive",
        Queries.UserStatus.Banned => "banned",
        _ => throw new ArgumentOutOfRangeException(nameof(value), value, null),
    };
}

public static class RtMoodExtensions {
    public static string ToDbValue(this Queries.RtMood value) => value switch {
        Queries.RtMood.Happy => "happy",
        Queries.RtMood.Sad => "sad",
        _ => throw new ArgumentOutOfRangeException(nameof(value), value, null),
    };
}
