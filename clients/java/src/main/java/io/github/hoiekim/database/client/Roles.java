package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * The roles of a database; see {@link Client#roles()}.
 *
 * <p>A role is a name with a password of its own and rights on tables. A
 * client connects as one by naming it ({@link Config#withRole},
 * {@code ?role=} in the URL) with the role's password, and each of its
 * statements is then refused unless the role holds the right for everything
 * the statement would read or change.
 */
public final class Roles {
    private final Client client;

    Roles(Client client) {
        this.client = client;
    }

    private Response call(Object... args) {
        return client.call(new Request(Codec.ADMIN, args));
    }

    /** Makes a role, which may do nothing until it is granted rights. */
    public void create(String name, String password) {
        Db.ok(call(Codec.CREATE_ROLE, name, password, false));
    }

    /** Makes a role unless there is one of that name, which is left as it is, password and rights. */
    public void createIfNotExists(String name, String password) {
        Db.ok(call(Codec.CREATE_ROLE, name, password, true));
    }

    /** Removes a role and its rights. Its connections are refused from their next statement on. */
    public void drop(String name) {
        Db.ok(call(Codec.DROP_ROLE, name, false));
    }

    public void dropIfExists(String name) {
        Db.ok(call(Codec.DROP_ROLE, name, true));
    }

    /** Changes a role's password. Connections already open stay open. */
    public void setPassword(String name, String password) {
        Db.ok(call(Codec.SET_ROLE_PASSWORD, name, password));
    }

    /** Gives a role rights on one table. */
    public void grant(String role, Rights rights, String table) {
        Db.ok(call(Codec.GRANT, role, Objects.requireNonNull(table, "table"), Objects.requireNonNull(rights, "rights")));
    }

    /**
     * Gives a role rights on every table of the database, those made later
     * included. {@link Rights#SCHEMA} so given is also the right to create
     * tables.
     */
    public void grantEverywhere(String role, Rights rights) {
        Db.ok(call(Codec.GRANT, role, null, Objects.requireNonNull(rights, "rights")));
    }

    /**
     * Takes rights on one table from a role. Fails, having changed nothing,
     * if the role holds one of them on every table: such a right is taken
     * with {@link #revokeEverywhere}.
     */
    public void revoke(String role, Rights rights, String table) {
        Db.ok(call(Codec.REVOKE, role, Objects.requireNonNull(table, "table"), Objects.requireNonNull(rights, "rights")));
    }

    /**
     * Takes rights from a role on every table, however they were granted.
     * When this returns, no statement that begins runs by them.
     */
    public void revokeEverywhere(String role, Rights rights) {
        Db.ok(call(Codec.REVOKE, role, null, Objects.requireNonNull(rights, "rights")));
    }

    /** Every role and what it may do, by role and then by table. */
    public List<RoleRights> list() {
        Response response = call(Codec.LIST_ROLES);
        if (response.kind != Codec.R_ROWS) {
            throw Db.unexpected("list roles");
        }
        Response.RowSet set = (Response.RowSet) response.value;
        List<RoleRights> listed = new ArrayList<>(set.rows.size());
        for (List<Object> row : set.rows) {
            if (row.size() != 3 || !(row.get(0) instanceof String role) || !(row.get(2) instanceof List<?> names)
                    || !(row.get(1) == null || row.get(1) instanceof String)) {
                throw Db.unexpected("list roles");
            }
            Rights rights = Rights.NONE;
            for (Object name : names) {
                if (!(name instanceof String word)) {
                    throw Db.unexpected("list roles");
                }
                try {
                    rights = rights.and(Rights.parse(word));
                } catch (IllegalArgumentException e) {
                    throw Db.unexpected("list roles");
                }
            }
            listed.add(new RoleRights(role, (String) row.get(1), rights));
        }
        return List.copyOf(listed);
    }
}
