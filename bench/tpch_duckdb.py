"""TPC-H's first and sixth queries asked of DuckDB over the rows that
`tpch_answers_for_duckdb` (engine/tests/scan.rs) wrote, and compared
with the answers it wrote of the scan and of the executor: groups and
counts the same, every sum and average within a part in a billion,
which is what adding the same doubles in another order may change.

    python3 bench/tpch_duckdb.py <TPCH_DIR>

Needs the `duckdb` package. Prints a line for each query and way, and
exits with 1 if any answer differs.
"""
import csv
import os
import sys

import duckdb

Q1 = """
select l_returnflag, l_linestatus,
       sum(l_quantity) as sum_qty,
       sum(l_extendedprice) as sum_base_price,
       sum(l_extendedprice * (1 - l_discount)) as sum_disc_price,
       sum(l_extendedprice * (1 - l_discount) * (1 + l_tax)) as sum_charge,
       avg(l_quantity) as avg_qty,
       avg(l_extendedprice) as avg_price,
       avg(l_discount) as avg_disc,
       count(*) as count_order
from lineitem
where l_shipdate <= date '1998-12-01' - interval 90 day
group by l_returnflag, l_linestatus
order by l_returnflag, l_linestatus
"""

Q6 = """
select sum(l_extendedprice * l_discount) as revenue
from lineitem
where l_shipdate >= date '1994-01-01'
  and l_shipdate < date '1994-01-01' + interval 1 year
  and l_discount between 0.06 - 0.01 and 0.06 + 0.01
  and l_quantity < 24
"""


def same(ours, theirs):
    if isinstance(theirs, str):
        return ours == theirs
    if isinstance(theirs, int) and not isinstance(theirs, bool):
        return int(ours) == theirs
    if theirs is None:
        return ours == ""
    ours = float(ours)
    return abs(ours - theirs) <= 1e-9 * max(abs(ours), abs(theirs), 1.0)


def main(directory):
    con = duckdb.connect()
    con.execute(
        "create table lineitem as select l_orderkey, l_partkey, l_suppkey, l_linenumber,"
        " l_quantity::double as l_quantity, l_extendedprice::double as l_extendedprice,"
        " l_discount::double as l_discount, l_tax::double as l_tax,"
        " l_returnflag::varchar as l_returnflag, l_linestatus::varchar as l_linestatus,"
        " date '1970-01-01' + l_shipdate::integer as l_shipdate,"
        " date '1970-01-01' + l_commitdate::integer as l_commitdate,"
        " date '1970-01-01' + l_receiptdate::integer as l_receiptdate,"
        " l_shipinstruct, l_shipmode, l_comment"
        f" from read_csv('{os.path.join(directory, 'lineitem.csv')}', header = true, all_varchar = false)"
    )
    rows = con.execute("select count(*) from lineitem").fetchone()[0]
    failed = False
    for name, sql in (("q1", Q1), ("q6", Q6)):
        theirs = con.execute(sql).fetchall()
        for way in ("scan", "executor"):
            with open(os.path.join(directory, f"{name}-{way}.tsv"), newline="") as f:
                ours = list(csv.reader(f, delimiter="\t"))[1:]
            equal = len(ours) == len(theirs) and all(len(a) == len(b) and all(same(x, y) for x, y in zip(a, b)) for a, b in zip(ours, theirs))
            failed |= not equal
            print(f"{name.upper()} by the {way}, {rows} rows: {'the same as DuckDB' if equal else 'DIFFERENT from DuckDB'} ({len(theirs)} rows)")
            if not equal:
                print("  ours:  ", ours)
                print("  DuckDB:", theirs)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
