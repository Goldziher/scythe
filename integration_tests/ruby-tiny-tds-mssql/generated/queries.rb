# frozen_string_literal: true
# scythe:provenance v=0.22.1 backend=ruby-tiny-tds engine=mssql schema=sch3:f761f948742217a4 queries=q1:e28b6d666ef6b1da options=opt1:cbf29ce484222325

require "tiny_tds"
require "bigdecimal"

module Queries
  class RecordNotFound < StandardError; end

  CreateOrderRow = Data.define(:id, :user_id, :total, :notes, :created_at)


  def self.create_order(client, id, user_id, total, notes)
    sql = "INSERT INTO orders (id, user_id, total, notes)
OUTPUT INSERTED.id, INSERTED.user_id, INSERTED.total, INSERTED.notes, INSERTED.created_at
VALUES (#{Integer(id)}, #{Integer(user_id)}, #{BigDecimal(total.to_s).to_s('F')}, #{notes.nil? ? 'NULL' : "'#{client.escape(notes)}'"})"
    result = client.execute(sql).first
    raise RecordNotFound, "create_order: no row found" if result.nil?
    CreateOrderRow.new(id: result["id"], user_id: result["user_id"], total: result["total"], notes: result["notes"], created_at: result["created_at"])
  end

  GetOrdersByUserRow = Data.define(:id, :total, :notes, :created_at)


  def self.get_orders_by_user(client, user_id)
    sql = "SELECT id, total, notes, created_at FROM orders WHERE user_id = #{Integer(user_id)} ORDER BY created_at DESC"
    results = client.execute(sql)
    results.map do |row|
      GetOrdersByUserRow.new(id: row["id"], total: row["total"], notes: row["notes"], created_at: row["created_at"])
    end
  end

  GetOrderTotalRow = Data.define(:total_sum)


  def self.get_order_total(client, user_id)
    sql = "SELECT SUM(total) AS total_sum FROM orders WHERE user_id = #{Integer(user_id)}"
    result = client.execute(sql).first
    raise RecordNotFound, "get_order_total: no row found" if result.nil?
    GetOrderTotalRow.new(total_sum: result["total_sum"])
  end

  def self.delete_orders_by_user(client, user_id)
    sql = "DELETE FROM orders WHERE user_id = #{Integer(user_id)}"
    client.execute(sql).affected_rows
  end

  GetUserByIdRow = Data.define(:id, :name, :email, :active, :created_at)


  def self.get_user_by_id(client, id)
    sql = "SELECT id, name, email, active, created_at FROM users WHERE id = #{Integer(id)}"
    result = client.execute(sql).first
    raise RecordNotFound, "get_user_by_id: no row found" if result.nil?
    GetUserByIdRow.new(id: result["id"], name: result["name"], email: result["email"], active: result["active"], created_at: result["created_at"])
  end

  ListActiveUsersRow = Data.define(:id, :name, :email)


  def self.list_active_users(client)
    results = client.execute("SELECT id, name, email FROM users WHERE active = CAST(1 AS BIT)")
    results.map do |row|
      ListActiveUsersRow.new(id: row["id"], name: row["name"], email: row["email"])
    end
  end

  CreateUserRow = Data.define(:id, :name, :email, :active, :created_at)


  def self.create_user(client, id, name, email, active)
    sql = "INSERT INTO users (id, name, email, active)
OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at
VALUES (#{Integer(id)}, '#{client.escape(name)}', #{email.nil? ? 'NULL' : "'#{client.escape(email)}'"}, #{(active ? 1 : 0)})"
    result = client.execute(sql).first
    raise RecordNotFound, "create_user: no row found" if result.nil?
    CreateUserRow.new(id: result["id"], name: result["name"], email: result["email"], active: result["active"], created_at: result["created_at"])
  end

  def self.update_user_email(client, email, id)
    sql = "UPDATE users SET email = #{email.nil? ? 'NULL' : "'#{client.escape(email)}'"} WHERE id = #{Integer(id)}"
    client.execute(sql).do
    nil
  end

  def self.delete_user(client, id)
    sql = "DELETE FROM users WHERE id = #{Integer(id)}"
    client.execute(sql).do
    nil
  end

  SearchUsersRow = Data.define(:id, :name, :email)


  def self.search_users(client, name)
    sql = "SELECT id, name, email FROM users WHERE name LIKE '#{client.escape(name)}'"
    results = client.execute(sql)
    results.map do |row|
      SearchUsersRow.new(id: row["id"], name: row["name"], email: row["email"])
    end
  end

end
