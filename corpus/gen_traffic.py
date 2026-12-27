"""Writes corpus/traffic.log: a small, deterministic MySQL general query log against corpus/seed.sql's `shop` schema.

Each known-bad migration in corpus/bad must change the answer to some of these statements; the known-good ones in
corpus/good must not (beyond what their expectations declare).

usage: python corpus/gen_traffic.py [corpus/traffic.log]
"""
import random
import sys
from datetime import datetime, timedelta, timezone

out = sys.argv[1] if len(sys.argv) > 1 else "corpus/traffic.log"
rng = random.Random(3)
t = datetime(2027, 1, 4, 9, 0, 0, tzinfo=timezone.utc)
lines = [
    "/usr/sbin/mysqld, Version: 8.0.40 (MySQL Community Server - GPL). started with:",
    "Tcp port: 3306  Unix socket: /var/run/mysqld/mysqld.sock",
    "Time                 Id Command    Argument",
]


def emit(cid, cmd, arg=""):
    global t
    t += timedelta(microseconds=rng.randint(500, 4000))
    lines.append(f"{t.strftime('%Y-%m-%dT%H:%M:%S.%fZ')}\t{cid:>5} {cmd}\t{arg}".rstrip("\t"))


def cust():
    return rng.randint(1, 2000)


def order():
    return rng.randint(1, 200000)


def connect(cid):
    emit(cid, "Connect", "app@10.0.0.7 on shop using TCP/IP")
    emit(cid, "Query", "SET NAMES utf8mb4")
    emit(cid, "Query", "SET SESSION sql_mode = 'STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION'")


def customers():  # session 11: reads of customers (dropped, renamed, collation)
    for _ in range(4):
        i = cust()
        yield f"SELECT id, name FROM customers WHERE id = {i}"
        yield f"SELECT * FROM customers WHERE ref = 'C-{cust()}'"
        yield f"SELECT * FROM customers WHERE id = {cust()}"
        yield f"SELECT id FROM customers WHERE name = 'customer {cust()}'"
        a, b, c = cust(), cust(), cust()
        yield f"SELECT c.ref, COUNT(o.id) FROM customers c JOIN orders o ON o.customer_id = c.id WHERE c.id IN ({a}, {b}, {c}) GROUP BY c.ref"


def orders():  # session 12: reads and inserts of orders (type narrowing, NOT NULL without default)
    for _ in range(4):
        yield f"SELECT id, status, total FROM orders WHERE customer_id = {cust()}"
        yield f"SELECT * FROM orders WHERE id = {order()}"
        yield f"INSERT INTO orders (customer_id, status, total, created_at) VALUES ({cust()}, 'new', {rng.randint(1, 900)}.{rng.randint(1, 99):02d}, NOW())"
        yield "SELECT LAST_INSERT_ID()"
        yield f"SELECT SUM(total) FROM orders WHERE customer_id = {cust()}"


def updates():  # session 13: updates whose trigger writes audit rows (trigger change)
    for _ in range(4):
        o = order()
        yield "BEGIN"
        yield f"UPDATE orders SET status = 'paid' WHERE id = {o}"
        yield f"UPDATE customers SET name = CONCAT(name, '.') WHERE id = {cust()}"
        yield "COMMIT"
        yield f"SELECT order_id, at FROM audit WHERE order_id = {o}"
        lo = cust()
        yield f"SELECT status, COUNT(*) FROM orders WHERE customer_id BETWEEN {lo} AND {lo + 20} GROUP BY status"


def prepared():  # session 14: a prepared statement, the clock and volatile functions
    yield ("Prepare", "SELECT id, total FROM orders WHERE customer_id = ? AND status = ?")
    for _ in range(4):
        yield ("Execute", f"SELECT id, total FROM orders WHERE customer_id = {cust()} AND status = '{rng.choice(['new', 'paid', 'sent'])}'")
        yield ("Query", rng.choice(["SELECT NOW(), CURDATE()", "SELECT RAND(), UUID()", "SELECT COUNT(*) FROM audit"]))


sessions = {11: customers(), 12: orders(), 13: updates(), 14: prepared()}
for cid in sessions:
    connect(cid)
n = 0
while sessions:
    cid = rng.choice(list(sessions))
    try:
        item = next(sessions[cid])
    except StopIteration:
        emit(cid, "Quit")
        del sessions[cid]
        continue
    cmd, sql = item if isinstance(item, tuple) else ("Query", item)
    emit(cid, cmd, sql)
    n += 1

with open(out, "w", encoding="utf-8", newline="\n") as f:
    f.write("\n".join(lines) + "\n")
print(f"{n} statements written to {out}")
