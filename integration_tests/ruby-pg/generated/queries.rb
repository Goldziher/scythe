# frozen_string_literal: true
# scythe:provenance v=0.23.0 backend=ruby-pg engine=postgresql schema=sch3:59e0edaa3ac94824 queries=q1:9ff53cc56b9a2723 options=opt1:cbf29ce484222325

require "bigdecimal/util"
require "json"

module Queries
  class RecordNotFound < StandardError; end

  module UserStatus
    ACTIVE = "active"
    INACTIVE = "inactive"
    BANNED = "banned"
    ALL = [ACTIVE, INACTIVE, BANNED].freeze
  end

  UserAddress = Data.define(:street, :city, :zip) do
    # ~keep board #219: pg hands back a PostgreSQL composite as its raw text form,
    # not this generated type; parse it here instead.
    def self.from_text(text)
      return nil if text.nil?

      f = _parse_composite_fields(text)
      new(
        street: f[0].nil? ? nil : f[0],
        city: f[1].nil? ? nil : f[1],
        zip: f[2].nil? ? nil : f[2]
      )
    end

    def to_pg_text
      "(" + [self.class._encode_composite_field(street), self.class._encode_composite_field(city), self.class._encode_composite_field(zip)].join(",") + ")"
    end

    def self._encode_composite_field(value)
      return "" if value.nil?
      raw = if value.respond_to?(:to_pg_text)
        value.to_pg_text
      elsif value.respond_to?(:value)
        value.value.to_s
      else
        value.to_s
      end
      return raw unless raw.empty? || raw.match?(/[(),\"\\]/) || raw != raw.strip
      '"' + raw.gsub('\\') { '\\\\' }.gsub('"', '""') + '"'
    end

    def self._parse_composite_fields(text)
      fields = []
      inner = text[1..-2]
      i = 0
      n = inner.length
      loop do
        chars = []
        is_null = false
        if i < n && inner[i] == '"'
          i += 1
          while i < n
            c = inner[i]
            if c == "\\" && i + 1 < n
              chars << inner[i + 1]
              i += 2
            elsif c == '"' && i + 1 < n && inner[i + 1] == '"'
              chars << '"'
              i += 2
            elsif c == '"'
              i += 1
              break
            else
              chars << c
              i += 1
            end
          end
        else
          start = i
          i += 1 while i < n && inner[i] != ','
          chars = inner[start...i].chars
          is_null = chars.empty?
        end
        fields << (is_null ? nil : chars.join)
        if i < n && inner[i] == ','
          i += 1
          next
        end
        break
      end
      fields
    end
  end


  ListUserIdsByIdsRow = Data.define(:id)


  def self.list_user_ids_by_ids(conn, ids)
    result = conn.exec_params("SELECT id FROM users WHERE id = ANY($1) ORDER BY id", [ids && PG::TextEncoder::Array.new.encode(ids)])
    result.map do |row|
      ListUserIdsByIdsRow.new(id: row["id"].to_i)
    end
  end

  ListUserIdsByStatusesRow = Data.define(:id)


  def self.list_user_ids_by_statuses(conn, statuses)
    result = conn.exec_params("SELECT id FROM users WHERE status = ANY($1) ORDER BY id", [statuses && PG::TextEncoder::Array.new.encode(statuses)])
    result.map do |row|
      ListUserIdsByStatusesRow.new(id: row["id"].to_i)
    end
  end

  EncodeBigintListRow = Data.define(:encoded)


  def self.encode_bigint_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::bigint[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_bigint_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeBigintListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  EncodeTextListRow = Data.define(:encoded)


  def self.encode_text_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::text[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_text_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeTextListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  EncodeUuidListRow = Data.define(:encoded)


  def self.encode_uuid_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::uuid[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_uuid_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeUuidListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  EncodeStatusListRow = Data.define(:encoded)


  def self.encode_status_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::user_status[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_status_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeStatusListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  EncodeNullableBigintListRow = Data.define(:encoded)


  def self.encode_nullable_bigint_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::bigint[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_nullable_bigint_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeNullableBigintListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  EncodeNullableTextListRow = Data.define(:encoded)


  def self.encode_nullable_text_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::text[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_nullable_text_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeNullableTextListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  EncodeNullableStatusListRow = Data.define(:encoded)


  def self.encode_nullable_status_list(conn, p1)
    result = conn.exec_params("SELECT to_jsonb($1::user_status[])::text AS encoded", [p1 && PG::TextEncoder::Array.new.encode(p1)])
    raise RecordNotFound, "encode_nullable_status_list: no row found" if result.ntuples.zero?
    row = result[0]
    EncodeNullableStatusListRow.new(encoded: row["encoded"]&.then { |v| v })
  end

  CreateOrderRow = Data.define(:id, :user_id, :total, :notes, :created_at)


  def self.create_order(conn, user_id, total, notes)
    result = conn.exec_params("INSERT INTO orders (user_id, total, notes) VALUES ($1, $2, $3) RETURNING id, user_id, total, notes, created_at", [user_id, total, notes])
    raise RecordNotFound, "create_order: no row found" if result.ntuples.zero?
    row = result[0]
    CreateOrderRow.new(id: row["id"].to_i, user_id: row["user_id"].to_i, total: row["total"].to_d, notes: row["notes"]&.then { |v| v }, created_at: row["created_at"])
  end

  GetOrdersByUserRow = Data.define(:id, :total, :notes, :created_at)


  def self.get_orders_by_user(conn, user_id)
    result = conn.exec_params("SELECT id, total, notes, created_at FROM orders WHERE user_id = $1 ORDER BY created_at DESC", [user_id])
    result.map do |row|
      GetOrdersByUserRow.new(id: row["id"].to_i, total: row["total"].to_d, notes: row["notes"]&.then { |v| v }, created_at: row["created_at"])
    end
  end

  GetOrderTotalRow = Data.define(:total_sum)


  def self.get_order_total(conn, user_id)
    result = conn.exec_params("SELECT SUM(total) AS total_sum FROM orders WHERE user_id = $1", [user_id])
    raise RecordNotFound, "get_order_total: no row found" if result.ntuples.zero?
    row = result[0]
    GetOrderTotalRow.new(total_sum: row["total_sum"]&.then { |v| v.to_d })
  end

  GetOrderWeightTotalRow = Data.define(:weight_total)


  def self.get_order_weight_total(conn, user_id)
    result = conn.exec_params("SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = $1", [user_id])
    raise RecordNotFound, "get_order_weight_total: no row found" if result.ntuples.zero?
    row = result[0]
    GetOrderWeightTotalRow.new(weight_total: row["weight_total"]&.then { |v| v.to_f })
  end

  def self.delete_orders_by_user(conn, user_id)
    result = conn.exec_params("DELETE FROM orders WHERE user_id = $1", [user_id])
    result.cmd_tuples.to_i
  end

  GetUserByIdRow = Data.define(:id, :name, :email, :status, :created_at)


  def self.get_user_by_id(conn, id)
    result = conn.exec_params("SELECT id, name, email, status, created_at FROM users WHERE id = $1", [id])
    raise RecordNotFound, "get_user_by_id: no row found" if result.ntuples.zero?
    row = result[0]
    GetUserByIdRow.new(id: row["id"].to_i, name: row["name"], email: row["email"]&.then { |v| v }, status: row["status"], created_at: row["created_at"])
  end

  ListActiveUsersRow = Data.define(:id, :name, :email)


  def self.list_active_users(conn, status)
    result = conn.exec_params("SELECT id, name, email FROM users WHERE status = $1", [status])
    result.map do |row|
      ListActiveUsersRow.new(id: row["id"].to_i, name: row["name"], email: row["email"]&.then { |v| v })
    end
  end

  CreateUserRow = Data.define(:id, :name, :email, :status, :created_at)


  def self.create_user(conn, name, email, status)
    result = conn.exec_params("INSERT INTO users (name, email, status) VALUES ($1, $2, $3) RETURNING id, name, email, status, created_at", [name, email, status])
    raise RecordNotFound, "create_user: no row found" if result.ntuples.zero?
    row = result[0]
    CreateUserRow.new(id: row["id"].to_i, name: row["name"], email: row["email"]&.then { |v| v }, status: row["status"], created_at: row["created_at"])
  end

  def self.update_user_email(conn, email, id)
    conn.exec_params("UPDATE users SET email = $1 WHERE id = $2", [email, id])
    nil
  end

  def self.delete_user(conn, id)
    conn.exec_params("DELETE FROM users WHERE id = $1", [id])
    nil
  end

  GetUserOrdersRow = Data.define(:id, :name, :total, :notes)


  def self.get_user_orders(conn, status)
    result = conn.exec_params("SELECT u.id, u.name, o.total, o.notes
FROM users u
LEFT JOIN orders o ON u.id = o.user_id
WHERE u.status = $1", [status])
    result.map do |row|
      GetUserOrdersRow.new(id: row["id"].to_i, name: row["name"], total: row["total"]&.then { |v| v.to_d }, notes: row["notes"]&.then { |v| v })
    end
  end

  CountUsersByStatusRow = Data.define(:status, :user_count)


  def self.count_users_by_status(conn, status)
    result = conn.exec_params("SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = $1", [status])
    raise RecordNotFound, "count_users_by_status: no row found" if result.ntuples.zero?
    row = result[0]
    CountUsersByStatusRow.new(status: row["status"], user_count: row["user_count"].to_i)
  end

  GetUserWithTagsRow = Data.define(:id, :name, :tag_name)


  def self.get_user_with_tags(conn, id)
    result = conn.exec_params("SELECT u.id, u.name, t.name AS tag_name
FROM users u
INNER JOIN user_tags ut ON u.id = ut.user_id
INNER JOIN tags t ON ut.tag_id = t.id
WHERE u.id = $1", [id])
    result.map do |row|
      GetUserWithTagsRow.new(id: row["id"].to_i, name: row["name"], tag_name: row["tag_name"])
    end
  end

  SearchUsersRow = Data.define(:id, :name, :email)


  def self.search_users(conn, name)
    result = conn.exec_params("SELECT id, name, email FROM users WHERE name LIKE $1", [name])
    result.map do |row|
      SearchUsersRow.new(id: row["id"].to_i, name: row["name"], email: row["email"]&.then { |v| v })
    end
  end

  GetUserProfileRow = Data.define(:id, :secondary_status, :address)


  def self.get_user_profile(conn, id)
    result = conn.exec_params("SELECT id, secondary_status, address FROM users WHERE id = $1", [id])
    raise RecordNotFound, "get_user_profile: no row found" if result.ntuples.zero?
    row = result[0]
    GetUserProfileRow.new(id: row["id"].to_i, secondary_status: row["secondary_status"]&.then { |v| v }, address: UserAddress.from_text(row["address"]))
  end

  RoundTripUserAddressRow = Data.define(:address)


  def self.round_trip_user_address(conn, address)
    result = conn.exec_params("INSERT INTO users (name, status, address)
VALUES ('Composite Parameter Round Trip', 'active', ($1::text::user_address))
RETURNING address", [address&.to_pg_text])
    raise RecordNotFound, "round_trip_user_address: no row found" if result.ntuples.zero?
    row = result[0]
    RoundTripUserAddressRow.new(address: UserAddress.from_text(row["address"]))
  end

  GetUserAsJsonRow = Data.define(:payload)


  def self.get_user_as_json(conn, id)
    result = conn.exec_params("SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = $1", [id])
    raise RecordNotFound, "get_user_as_json: no row found" if result.ntuples.zero?
    row = result[0]
    GetUserAsJsonRow.new(payload: row["payload"]&.then { |v| JSON.parse(v) })
  end

  GetUsersAsJsonRow = Data.define(:payload)


  def self.get_users_as_json(conn)
    result = conn.exec_params("SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u", [])
    raise RecordNotFound, "get_users_as_json: no row found" if result.ntuples.zero?
    row = result[0]
    GetUsersAsJsonRow.new(payload: row["payload"]&.then { |v| JSON.parse(v) })
  end

  GetUserOrdersAsJsonRow = Data.define(:payload)


  def self.get_user_orders_as_json(conn, id)
    result = conn.exec_params("SELECT json_agg(o.* ORDER BY o.id) AS payload
FROM users u
LEFT JOIN orders o ON o.user_id = u.id
WHERE u.id = $1
GROUP BY u.id", [id])
    raise RecordNotFound, "get_user_orders_as_json: no row found" if result.ntuples.zero?
    row = result[0]
    GetUserOrdersAsJsonRow.new(payload: row["payload"]&.then { |v| JSON.parse(v) })
  end

end
