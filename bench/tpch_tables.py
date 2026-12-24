"""TPC-H's eight tables, and its queries asked of DuckDB over them and
compared with the answers a sharded database gave (G6 of
docs/SCALING.md).

    python3 bench/tpch_tables.py generate <TPCH_DIR> [scale]
    TPCH_DIR=<TPCH_DIR> cargo test --release -p hoie-database --features cluster \
        --test cluster tpch_over_servers -- --ignored --nocapture
    python3 bench/tpch_tables.py compare <TPCH_DIR>

`generate` writes the tables as `<table>.tbl`, columns split by `|`,
drawn as the benchmark's own generator draws them (TPC-H 3.0.1, section
4.2.3): the same keys, the same domains and the same relations between
columns, from a generator of its own with a fixed seed, so the same
rows each time. Not dbgen's rows, nor its comments' grammar: a comment
is words from a list, and the words some queries look for are among
them. Money is a float, as the engine's tests hold it, and a date is a
date. `compare` reads the tables into DuckDB, asks it the benchmark's
twenty-two queries (`QUERIES`, below), and compares with `answers/qN.tsv`:
the same rows in the same order, texts, dates and integers the same,
and every float within a part in a billion, which is what adding the
same floats in another order may change. It exits with 1 if any differs.

Needs the `duckdb` package for `compare`.
"""
import csv
import datetime
import os
import random
import sys

REGIONS = ["AFRICA", "AMERICA", "ASIA", "EUROPE", "MIDDLE EAST"]
NATIONS = [
    ("ALGERIA", 0), ("ARGENTINA", 1), ("BRAZIL", 1), ("CANADA", 1), ("EGYPT", 4),
    ("ETHIOPIA", 0), ("FRANCE", 3), ("GERMANY", 3), ("INDIA", 2), ("INDONESIA", 2),
    ("IRAN", 4), ("IRAQ", 4), ("JAPAN", 2), ("JORDAN", 4), ("KENYA", 0),
    ("MOROCCO", 0), ("MOZAMBIQUE", 0), ("PERU", 1), ("CHINA", 2), ("ROMANIA", 3),
    ("SAUDI ARABIA", 4), ("VIETNAM", 2), ("RUSSIA", 3), ("UNITED KINGDOM", 3), ("UNITED STATES", 1),
]
COLORS = (
    "almond antique aquamarine azure beige bisque black blanched blue blush brown burlywood burnished "
    "chartreuse chiffon chocolate coral cornflower cornsilk cream cyan dark deep dim dodger drab firebrick "
    "floral forest frosted gainsboro ghost goldenrod green grey honeydew hot indian ivory khaki lace "
    "lavender lawn lemon light lime linen magenta maroon medium metallic midnight mint misty moccasin "
    "navajo navy olive orange orchid pale papaya peach peru pink plum powder puff purple red rose rosy "
    "royal saddle salmon sandy seashell sienna sky slate smoke snow spring steel tan thistle tomato "
    "turquoise violet wheat white yellow"
).split()
TYPE1 = ["STANDARD", "SMALL", "MEDIUM", "LARGE", "ECONOMY", "PROMO"]
TYPE2 = ["ANODIZED", "BURNISHED", "PLATED", "POLISHED", "BRUSHED"]
TYPE3 = ["TIN", "NICKEL", "BRASS", "STEEL", "COPPER"]
CONTAINER1 = ["SM", "LG", "MED", "JUMBO", "WRAP"]
CONTAINER2 = ["CASE", "BOX", "BAG", "JAR", "PKG", "PACK", "CAN", "DRUM"]
SEGMENTS = ["AUTOMOBILE", "BUILDING", "FURNITURE", "MACHINERY", "HOUSEHOLD"]
PRIORITIES = ["1-URGENT", "2-HIGH", "3-MEDIUM", "4-NOT SPECIFIED", "5-LOW"]
INSTRUCTIONS = ["DELIVER IN PERSON", "COLLECT COD", "NONE", "TAKE BACK RETURN"]
MODES = ["REG AIR", "AIR", "RAIL", "SHIP", "TRUCK", "MAIL", "FOB"]
WORDS = (
    "furiously sly careful blithe quick fluffy slow quiet ruthless thin close dogged daring brave stealthy "
    "permanent enticing idle busy regular final ironic even bold silent foxes ideas theodolites pinto beans "
    "instructions dependencies excuses platelets asymptotes courts dolphins multipliers sauternes warthogs "
    "frets dinos attainments somas Tiresias patterns forges braids hockey players frays warhorses dugouts "
    "notornis epitaphs pearls tithes waters orbits gifts sheaves depths sentiments decoys realms pains "
    "grouches escapades special requests packages accounts deposits haggle sleep wake are cajole detect "
    "integrate nag boost doze among across against along above"
).split()

START = datetime.date(1992, 1, 1)
END = datetime.date(1998, 12, 31)
CURRENT = datetime.date(1995, 6, 17)


def comment(rng, low, high):
    text = ""
    while len(text) < low:
        text += ("" if not text else " ") + rng.choice(WORDS)
    return text[: rng.randint(low, high)].strip() or "x"


def phone(rng, nation):
    return f"{nation + 10}-{rng.randint(100, 999)}-{rng.randint(100, 999)}-{rng.randint(1000, 9999)}"


def money(cents):
    return f"{cents // 100}.{cents % 100:02d}" if cents >= 0 else f"-{(-cents) // 100}.{(-cents) % 100:02d}"


def retail(partkey):
    return (90000 + ((partkey // 10) % 20001) + 100 * (partkey % 1000))


def generate(directory, scale):
    rng = random.Random(117)
    os.makedirs(directory, exist_ok=True)
    suppliers, parts, customers = int(10_000 * scale), int(200_000 * scale), int(150_000 * scale)
    orders = int(1_500_000 * scale)

    def table(name, rows):
        with open(os.path.join(directory, f"{name}.tbl"), "w") as f:
            for row in rows:
                f.write("|".join(str(v) for v in row) + "\n")

    table("region", ([key, name, comment(rng, 31, 115)] for key, name in enumerate(REGIONS)))
    table("nation", ([key, name, region, comment(rng, 31, 114)] for key, (name, region) in enumerate(NATIONS)))

    # A twentieth of a thousandth of the suppliers' comments speak of
    # complaints, and as many of recommendations (4.2.3).
    complaints = set(rng.sample(range(1, suppliers + 1), max(1, suppliers // 2000)))
    recommends = set(rng.sample(sorted(set(range(1, suppliers + 1)) - complaints), max(1, suppliers // 2000)))

    def supplier_rows():
        for key in range(1, suppliers + 1):
            nation = rng.randint(0, 24)
            text = comment(rng, 25, 100)
            if key in complaints or key in recommends:
                text = text[:20] + " Customer " + ("Complaints" if key in complaints else "Recommends") + " " + text[20:40]
            yield [key, f"Supplier#{key:09d}", comment(rng, 10, 40), nation, phone(rng, nation), money(rng.randint(-99999, 999999)), text]

    table("supplier", supplier_rows())

    def part_rows():
        for key in range(1, parts + 1):
            m, n = rng.randint(1, 5), rng.randint(1, 5)
            yield [
                key,
                " ".join(rng.sample(COLORS, 5)),
                f"Manufacturer#{m}",
                f"Brand#{m}{n}",
                f"{rng.choice(TYPE1)} {rng.choice(TYPE2)} {rng.choice(TYPE3)}",
                rng.randint(1, 50),
                f"{rng.choice(CONTAINER1)} {rng.choice(CONTAINER2)}",
                money(retail(key)),
                comment(rng, 5, 22),
            ]

    table("part", part_rows())

    def supplier_of(part, i):
        return (part + (i * ((suppliers // 4) + (part - 1) // suppliers))) % suppliers + 1

    def partsupp_rows():
        for part in range(1, parts + 1):
            for i in range(4):
                yield [part, supplier_of(part, i), rng.randint(1, 9999), money(rng.randint(100, 100000)), comment(rng, 49, 198)]

    table("partsupp", partsupp_rows())

    def customer_rows():
        for key in range(1, customers + 1):
            nation = rng.randint(0, 24)
            yield [key, f"Customer#{key:09d}", comment(rng, 10, 40), nation, phone(rng, nation), money(rng.randint(-99999, 999999)), rng.choice(SEGMENTS), comment(rng, 29, 116)]

    table("customer", customer_rows())

    last_order = END - datetime.timedelta(days=151)
    span = (last_order - START).days
    with open(os.path.join(directory, "orders.tbl"), "w") as o, open(os.path.join(directory, "lineitem.tbl"), "w") as l:
        for i in range(orders):
            # Eight keys of every 32 are used: the others are left for
            # the refresh functions.
            key = (i // 8) * 32 + i % 8 + 1
            # A third of the customers order nothing.
            customer = rng.randint(1, customers)
            while customer % 3 == 0:
                customer = rng.randint(1, customers)
            ordered = START + datetime.timedelta(days=rng.randint(0, span))
            total, statuses = 0, set()
            lines = []
            for number in range(1, rng.randint(1, 7) + 1):
                part = rng.randint(1, parts)
                supplier = supplier_of(part, rng.randint(0, 3))
                quantity = rng.randint(1, 50)
                price = quantity * retail(part)
                discount, tax = rng.randint(0, 10), rng.randint(0, 8)
                shipped = ordered + datetime.timedelta(days=rng.randint(1, 121))
                committed = ordered + datetime.timedelta(days=rng.randint(30, 90))
                received = shipped + datetime.timedelta(days=rng.randint(1, 30))
                flag = rng.choice("RA") if received <= CURRENT else "N"
                status = "O" if shipped > CURRENT else "F"
                statuses.add(status)
                total += price * (100 + tax) * (100 - discount)
                lines.append([key, part, supplier, number, quantity, money(price), f"0.{discount:02d}", f"0.{tax:02d}", flag, status, shipped, committed, received, rng.choice(INSTRUCTIONS), rng.choice(MODES), comment(rng, 10, 43)])
            status = "F" if statuses == {"F"} else "O" if statuses == {"O"} else "P"
            o.write("|".join(str(v) for v in [key, customer, status, money(round(total / 10000)), ordered, rng.choice(PRIORITIES), f"Clerk#{rng.randint(1, max(1, int(1000 * scale))):09d}", 0, comment(rng, 19, 78)]) + "\n")
            for line in lines:
                l.write("|".join(str(v) for v in line) + "\n")


SCHEMA = {
    "region": "r_regionkey integer, r_name varchar, r_comment varchar",
    "nation": "n_nationkey integer, n_name varchar, n_regionkey integer, n_comment varchar",
    "supplier": "s_suppkey integer, s_name varchar, s_address varchar, s_nationkey integer, s_phone varchar, s_acctbal double, s_comment varchar",
    "part": "p_partkey integer, p_name varchar, p_mfgr varchar, p_brand varchar, p_type varchar, p_size integer, p_container varchar, p_retailprice double, p_comment varchar",
    "partsupp": "ps_partkey integer, ps_suppkey integer, ps_availqty integer, ps_supplycost double, ps_comment varchar",
    "customer": "c_custkey integer, c_name varchar, c_address varchar, c_nationkey integer, c_phone varchar, c_acctbal double, c_mktsegment varchar, c_comment varchar",
    "orders": "o_orderkey integer, o_custkey integer, o_orderstatus varchar, o_totalprice double, o_orderdate date, o_orderpriority varchar, o_clerk varchar, o_shippriority integer, o_comment varchar",
    "lineitem": "l_orderkey integer, l_partkey integer, l_suppkey integer, l_linenumber integer, l_quantity double, l_extendedprice double, l_discount double, l_tax double, l_returnflag varchar, l_linestatus varchar, l_shipdate date, l_commitdate date, l_receiptdate date, l_shipinstruct varchar, l_shipmode varchar, l_comment varchar",
}

# TPC-H's queries with the substitution parameters of its validation run
# (2.4.n.4), all twenty-two.
QUERIES = {
    1: """select l_returnflag, l_linestatus, sum(l_quantity), sum(l_extendedprice),
        sum(l_extendedprice * (1 - l_discount)), sum(l_extendedprice * (1 - l_discount) * (1 + l_tax)),
        avg(l_quantity), avg(l_extendedprice), avg(l_discount), count(*)
        from lineitem where l_shipdate <= date '1998-12-01' - interval 90 day
        group by l_returnflag, l_linestatus order by l_returnflag, l_linestatus""",
    2: """select s_acctbal, s_name, n_name, p_partkey, p_mfgr, s_address, s_phone, s_comment
        from part, supplier, partsupp, nation, region
        where p_partkey = ps_partkey and s_suppkey = ps_suppkey and p_size = 15 and p_type like '%BRASS'
          and s_nationkey = n_nationkey and n_regionkey = r_regionkey and r_name = 'EUROPE'
          and ps_supplycost = (select min(ps_supplycost) from partsupp, supplier, nation, region
              where p_partkey = ps_partkey and s_suppkey = ps_suppkey and s_nationkey = n_nationkey
                and n_regionkey = r_regionkey and r_name = 'EUROPE')
        order by s_acctbal desc, n_name, s_name, p_partkey limit 100""",
    3: """select l_orderkey, sum(l_extendedprice * (1 - l_discount)) as revenue, o_orderdate, o_shippriority
        from customer, orders, lineitem
        where c_mktsegment = 'BUILDING' and c_custkey = o_custkey and l_orderkey = o_orderkey
          and o_orderdate < date '1995-03-15' and l_shipdate > date '1995-03-15'
        group by l_orderkey, o_orderdate, o_shippriority order by revenue desc, o_orderdate limit 10""",
    4: """select o_orderpriority, count(*) from orders
        where o_orderdate >= date '1993-07-01' and o_orderdate < date '1993-07-01' + interval 3 month
          and exists (select * from lineitem where l_orderkey = o_orderkey and l_commitdate < l_receiptdate)
        group by o_orderpriority order by o_orderpriority""",
    5: """select n_name, sum(l_extendedprice * (1 - l_discount)) as revenue
        from customer, orders, lineitem, supplier, nation, region
        where c_custkey = o_custkey and l_orderkey = o_orderkey and l_suppkey = s_suppkey
          and c_nationkey = s_nationkey and s_nationkey = n_nationkey and n_regionkey = r_regionkey
          and r_name = 'ASIA' and o_orderdate >= date '1994-01-01' and o_orderdate < date '1995-01-01'
        group by n_name order by revenue desc""",
    6: """select sum(l_extendedprice * l_discount) from lineitem
        where l_shipdate >= date '1994-01-01' and l_shipdate < date '1995-01-01'
          and l_discount between 0.06 - 0.01 and 0.06 + 0.01 and l_quantity < 24""",
    7: """select n1.n_name as supp_nation, n2.n_name as cust_nation, year(l_shipdate) as l_year,
          sum(l_extendedprice * (1 - l_discount)) as revenue
        from supplier, lineitem, orders, customer, nation n1, nation n2
        where s_suppkey = l_suppkey and o_orderkey = l_orderkey and c_custkey = o_custkey
          and s_nationkey = n1.n_nationkey and c_nationkey = n2.n_nationkey
          and ((n1.n_name = 'FRANCE' and n2.n_name = 'GERMANY') or (n1.n_name = 'GERMANY' and n2.n_name = 'FRANCE'))
          and l_shipdate between date '1995-01-01' and date '1996-12-31'
        group by supp_nation, cust_nation, l_year order by supp_nation, cust_nation, l_year""",
    8: """select year(o_orderdate) as o_year,
          sum(case when n2.n_name = 'BRAZIL' then l_extendedprice * (1 - l_discount) else 0 end)
            / sum(l_extendedprice * (1 - l_discount)) as mkt_share
        from part, supplier, lineitem, orders, customer, nation n1, nation n2, region
        where p_partkey = l_partkey and s_suppkey = l_suppkey and l_orderkey = o_orderkey
          and o_custkey = c_custkey and c_nationkey = n1.n_nationkey and n1.n_regionkey = r_regionkey
          and r_name = 'AMERICA' and s_nationkey = n2.n_nationkey
          and o_orderdate between date '1995-01-01' and date '1996-12-31' and p_type = 'ECONOMY ANODIZED STEEL'
        group by o_year order by o_year""",
    9: """select n_name as nation, year(o_orderdate) as o_year,
          sum(l_extendedprice * (1 - l_discount) - ps_supplycost * l_quantity) as sum_profit
        from part, supplier, lineitem, partsupp, orders, nation
        where s_suppkey = l_suppkey and ps_suppkey = l_suppkey and ps_partkey = l_partkey
          and p_partkey = l_partkey and o_orderkey = l_orderkey and s_nationkey = n_nationkey
          and p_name like '%green%'
        group by n_name, year(o_orderdate) order by nation, o_year desc""",
    10: """select c_custkey, c_name, sum(l_extendedprice * (1 - l_discount)) as revenue, c_acctbal,
          n_name, c_address, c_phone, c_comment
        from customer, orders, lineitem, nation
        where c_custkey = o_custkey and l_orderkey = o_orderkey and o_orderdate >= date '1993-10-01'
          and o_orderdate < date '1994-01-01' and l_returnflag = 'R' and c_nationkey = n_nationkey
        group by c_custkey, c_name, c_acctbal, c_phone, n_name, c_address, c_comment
        order by revenue desc, c_custkey limit 20""",
    11: """select ps_partkey, sum(ps_supplycost * ps_availqty) as value
        from partsupp, supplier, nation
        where ps_suppkey = s_suppkey and s_nationkey = n_nationkey and n_name = 'GERMANY'
        group by ps_partkey having sum(ps_supplycost * ps_availqty) > (
          select sum(ps_supplycost * ps_availqty) * 0.0001 from partsupp, supplier, nation
          where ps_suppkey = s_suppkey and s_nationkey = n_nationkey and n_name = 'GERMANY')
        order by value desc, ps_partkey""",
    12: """select l_shipmode,
          sum(case when o_orderpriority = '1-URGENT' or o_orderpriority = '2-HIGH' then 1 else 0 end),
          sum(case when o_orderpriority <> '1-URGENT' and o_orderpriority <> '2-HIGH' then 1 else 0 end)
        from orders, lineitem
        where o_orderkey = l_orderkey and l_shipmode in ('MAIL', 'SHIP') and l_commitdate < l_receiptdate
          and l_shipdate < l_commitdate and l_receiptdate >= date '1994-01-01' and l_receiptdate < date '1995-01-01'
        group by l_shipmode order by l_shipmode""",
    13: """select c_count, count(*) as custdist
        from (select c_custkey, count(o_orderkey) as c_count from customer
              left outer join orders on c_custkey = o_custkey and o_comment not like '%special%requests%'
              group by c_custkey) as c_orders
        group by c_count order by custdist desc, c_count desc""",
    14: """select 100.00 * sum(case when p_type like 'PROMO%' then l_extendedprice * (1 - l_discount) else 0 end)
          / sum(l_extendedprice * (1 - l_discount))
        from lineitem, part
        where l_partkey = p_partkey and l_shipdate >= date '1995-09-01' and l_shipdate < date '1995-10-01'""",
    15: """with revenue as materialized (
          select l_suppkey as supplier_no, sum(l_extendedprice * (1 - l_discount)) as total_revenue from lineitem
          where l_shipdate >= date '1996-01-01' and l_shipdate < date '1996-01-01' + interval 3 month
          group by l_suppkey)
        select s_suppkey, s_name, s_address, s_phone, total_revenue from supplier, revenue
        where s_suppkey = supplier_no and total_revenue = (select max(total_revenue) from revenue)
        order by s_suppkey""",
    16: """select p_brand, p_type, p_size, count(distinct ps_suppkey) as supplier_cnt
        from partsupp, part
        where p_partkey = ps_partkey and p_brand <> 'Brand#45' and p_type not like 'MEDIUM POLISHED%'
          and p_size in (49, 14, 23, 45, 19, 3, 36, 9)
          and ps_suppkey not in (select s_suppkey from supplier where s_comment like '%Customer%Complaints%')
        group by p_brand, p_type, p_size order by supplier_cnt desc, p_brand, p_type, p_size""",
    17: """select sum(l_extendedprice) / 7.0 as avg_yearly from lineitem, part
        where p_partkey = l_partkey and p_brand = 'Brand#23' and p_container = 'MED BOX'
          and l_quantity < (select 0.2 * avg(l_quantity) from lineitem where l_partkey = p_partkey)""",
    18: """select c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice, sum(l_quantity)
        from customer, orders, lineitem
        where o_orderkey in (select l_orderkey from lineitem group by l_orderkey having sum(l_quantity) > 300)
          and c_custkey = o_custkey and o_orderkey = l_orderkey
        group by c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice
        order by o_totalprice desc, o_orderdate, o_orderkey limit 100""",
    19: """select sum(l_extendedprice * (1 - l_discount)) from lineitem, part
        where (p_partkey = l_partkey and p_brand = 'Brand#12' and p_container in ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG')
            and l_quantity >= 1 and l_quantity <= 1 + 10 and p_size between 1 and 5
            and l_shipmode in ('AIR', 'AIR REG') and l_shipinstruct = 'DELIVER IN PERSON')
          or (p_partkey = l_partkey and p_brand = 'Brand#23' and p_container in ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK')
            and l_quantity >= 10 and l_quantity <= 10 + 10 and p_size between 1 and 10
            and l_shipmode in ('AIR', 'AIR REG') and l_shipinstruct = 'DELIVER IN PERSON')
          or (p_partkey = l_partkey and p_brand = 'Brand#34' and p_container in ('LG CASE', 'LG BOX', 'LG PACK', 'LG PKG')
            and l_quantity >= 20 and l_quantity <= 20 + 10 and p_size between 1 and 15
            and l_shipmode in ('AIR', 'AIR REG') and l_shipinstruct = 'DELIVER IN PERSON')""",
    20: """select s_name, s_address from supplier, nation
        where s_suppkey in (select ps_suppkey from partsupp
            where ps_partkey in (select p_partkey from part where p_name like 'forest%')
              and ps_availqty > (select 0.5 * sum(l_quantity) from lineitem
                  where l_partkey = ps_partkey and l_suppkey = ps_suppkey
                    and l_shipdate >= date '1994-01-01' and l_shipdate < date '1994-01-01' + interval 1 year))
          and s_nationkey = n_nationkey and n_name = 'CANADA'
        order by s_name""",
    21: """select s_name, count(*) as numwait
        from supplier, lineitem l1, orders, nation
        where s_suppkey = l1.l_suppkey and o_orderkey = l1.l_orderkey and o_orderstatus = 'F'
          and l1.l_receiptdate > l1.l_commitdate
          and exists (select * from lineitem l2 where l2.l_orderkey = l1.l_orderkey and l2.l_suppkey <> l1.l_suppkey)
          and not exists (select * from lineitem l3 where l3.l_orderkey = l1.l_orderkey
              and l3.l_suppkey <> l1.l_suppkey and l3.l_receiptdate > l3.l_commitdate)
          and s_nationkey = n_nationkey and n_name = 'SAUDI ARABIA'
        group by s_name order by numwait desc, s_name limit 100""",
    22: """select cntrycode, count(*) as numcust, sum(c_acctbal) as totacctbal
        from (select substring(c_phone from 1 for 2) as cntrycode, c_acctbal from customer
              where substring(c_phone from 1 for 2) in ('13', '31', '23', '29', '30', '18', '17')
                and c_acctbal > (select avg(c_acctbal) from customer
                    where c_acctbal > 0.00 and substring(c_phone from 1 for 2) in ('13', '31', '23', '29', '30', '18', '17'))
                and not exists (select * from orders where o_custkey = c_custkey)) as custsale
        group by cntrycode order by cntrycode""",
}


def same(ours, theirs):
    if isinstance(theirs, str):
        return ours == theirs
    if isinstance(theirs, bool):
        return ours == str(theirs).lower()
    if isinstance(theirs, datetime.date):
        return ours != "" and int(ours) == (theirs - datetime.date(1970, 1, 1)).days
    if isinstance(theirs, int):
        return ours != "" and float(ours) == theirs
    if theirs is None:
        return ours == ""
    ours = float(ours)
    theirs = float(theirs)
    return abs(ours - theirs) <= 1e-9 * max(abs(ours), abs(theirs), 1.0)


def compare(directory):
    import duckdb

    con = duckdb.connect()
    for name, columns in SCHEMA.items():
        con.execute(f"create table {name} ({columns})")
        con.execute(f"insert into {name} select * from read_csv('{os.path.join(directory, name + '.tbl')}', delim = '|', header = false, quote = '', escape = '', columns = {{{', '.join(repr(c.split()[0]) + ': ' + repr(c.split()[1].upper()) for c in columns.split(', '))}}})")
    rows = con.execute("select count(*) from lineitem").fetchone()[0]
    failed = False
    # Q13 and Q15 are also asked of one database, where they have been
    # (`tpch_groupings_of_groupings_over_one_database`).
    of_one = [n for n in (13, 15) if os.path.exists(os.path.join(directory, "answers", f"q{n}-one.tsv"))]
    for n, sql in [*QUERIES.items(), *((f"{n}-one", QUERIES[n]) for n in of_one)]:
        theirs = con.execute(sql).fetchall()
        path = os.path.join(directory, "answers", f"q{n}.tsv")
        if not os.path.exists(path):
            print(f"Q{n}: NOT ANSWERED by the database")
            failed = True
            continue
        with open(path, newline="") as f:
            ours = list(csv.reader(f, delimiter="\t", quoting=csv.QUOTE_NONE))[1:]
        equal = len(ours) == len(theirs) and all(len(a) == len(b) and all(same(x, y) for x, y in zip(a, b)) for a, b in zip(ours, theirs))
        failed |= not equal
        print(f"Q{n}, {rows} lines: {'the same as DuckDB' if equal else 'DIFFERENT from DuckDB'} ({len(theirs)} rows)")
        if not equal:
            for i, (a, b) in enumerate(zip(ours, theirs)):
                if not (len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))):
                    print("  first difference at row", i)
                    print("  ours:  ", a)
                    print("  DuckDB:", b)
                    break
            else:
                print(f"  ours has {len(ours)} rows, DuckDB {len(theirs)}")
    return 1 if failed else 0


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "generate":
        generate(sys.argv[2], float(sys.argv[3]) if len(sys.argv) > 3 else 0.1)
        sys.exit(0)
    if len(sys.argv) == 3 and sys.argv[1] == "compare":
        sys.exit(compare(sys.argv[2]))
    print(__doc__)
    sys.exit(2)
