package database

import (
	"context"
	"strings"
)

// Roles, and the rights they hold on tables.

// Rights is a set of what a role may do to a table: five rights, each a
// bit. They are the five things a statement can do to a table that
// differ in what they risk. There is no right to grant rights: a
// database's own password does that, and a role never does.
type Rights uint8

const (
	RightsNone Rights = 0
	// RightsRead is being shown what a table's rows hold, by any way a
	// statement can learn it: a query, a join, a subquery, Returning, the
	// rows an update or a delete picks, a foreign key's check.
	RightsRead Rights = 1
	// RightsInsert is adding rows. A role with this alone can file what
	// it has (an event, an order) and neither see nor change what others
	// filed.
	RightsInsert Rights = 2
	// RightsUpdate is changing the rows there are.
	RightsUpdate Rights = 4
	// RightsDelete is removing them. Apart from RightsUpdate, because a
	// table that may be corrected is often one that may not be emptied.
	RightsDelete Rights = 8
	// RightsSchema is changing what the table is: its columns and
	// indexes, and whether it exists.
	RightsSchema Rights = 16
	// RightsWrite is inserting, updating and deleting: every change to rows.
	RightsWrite = RightsInsert | RightsUpdate | RightsDelete
	// RightsAll is every right.
	RightsAll Rights = 31
)

// rightNames is each right with its name, in the order of their bits.
var rightNames = []struct {
	right Rights
	name  string
}{{RightsRead, "read"}, {RightsInsert, "insert"}, {RightsUpdate, "update"}, {RightsDelete, "delete"}, {RightsSchema, "schema"}}

// ParseRights reads names separated by commas: the five rights (read,
// insert, update, delete, schema), write for the three that change
// rows, all for every one.
func ParseRights(text string) (Rights, error) {
	var rights Rights
	for _, word := range strings.Split(text, ",") {
		word = strings.TrimSpace(word)
		switch word {
		case "write":
			rights |= RightsWrite
			continue
		case "all":
			rights |= RightsAll
			continue
		}
		found := false
		for _, named := range rightNames {
			if named.name == word {
				rights |= named.right
				found = true
			}
		}
		if !found {
			return 0, dbError(CodeInvalidRequest, "%q is not a right: the rights are read, insert, update, delete and schema, with write for the middle three and all for every one", word)
		}
	}
	return rights, nil
}

// Contains is whether every right of other is in the set.
func (r Rights) Contains(other Rights) bool { return r&other == other }

// Names are the names of the rights in the set.
func (r Rights) Names() []string {
	names := []string{}
	for _, named := range rightNames {
		if r.Contains(named.right) {
			names = append(names, named.name)
		}
	}
	return names
}

// String is the names of the rights, separated by commas.
func (r Rights) String() string { return strings.Join(r.Names(), ", ") }

// RoleRights is what a role of the database may do: one entry of
// Roles.List.
type RoleRights struct {
	Role string
	// Table is the table the rights are on; empty for the rights the
	// role holds on every table, which every role is listed with, held
	// or not.
	Table  string
	Rights Rights
}

// Roles is the roles of the client's database. See Client.Roles.
//
// A role is a name with a password of its own and rights on tables. A
// client connects as one by naming it (Config.Role, ?role= in the URL)
// with the role's password, and each of its statements is then refused
// unless the role holds the right for everything the statement would
// read or change.
type Roles struct{ client *Client }

// Roles is the roles of the client's database. Managing them takes a
// connection with the database's own password, not a role's.
func (c *Client) Roles() *Roles { return &Roles{c} }

// Create makes a role, which may do nothing until it is granted rights.
func (r *Roles) Create(ctx context.Context, name, password string) error {
	return ok(r.client.call(ctx, createRoleRequest(name, password, false)))
}

// CreateIfNotExists makes a role unless there is one of that name, which
// is left as it is, password and rights.
func (r *Roles) CreateIfNotExists(ctx context.Context, name, password string) error {
	return ok(r.client.call(ctx, createRoleRequest(name, password, true)))
}

// Drop removes a role and its rights. Its connections are refused from
// their next statement on.
func (r *Roles) Drop(ctx context.Context, name string) error {
	return ok(r.client.call(ctx, dropRoleRequest(name, false)))
}

func (r *Roles) DropIfExists(ctx context.Context, name string) error {
	return ok(r.client.call(ctx, dropRoleRequest(name, true)))
}

// SetPassword changes a role's password. Connections already open stay
// open.
func (r *Roles) SetPassword(ctx context.Context, name, password string) error {
	return ok(r.client.call(ctx, setRolePasswordRequest(name, password)))
}

// Grant gives a role rights on one table. A set that holds a bit that is
// no right is refused before anything is sent.
func (r *Roles) Grant(ctx context.Context, role string, rights Rights, table string) error {
	return ok(r.client.call(ctx, rightsRequest(adminGrant, role, &table, rights)))
}

// GrantEverywhere gives a role rights on every table of the database,
// those made later included. RightsSchema so given is also the right to
// create tables.
func (r *Roles) GrantEverywhere(ctx context.Context, role string, rights Rights) error {
	return ok(r.client.call(ctx, rightsRequest(adminGrant, role, nil, rights)))
}

// Revoke takes rights on one table from a role. It fails, having changed
// nothing, if the role holds one of them on every table: such a right is
// taken with RevokeEverywhere.
func (r *Roles) Revoke(ctx context.Context, role string, rights Rights, table string) error {
	return ok(r.client.call(ctx, rightsRequest(adminRevoke, role, &table, rights)))
}

// RevokeEverywhere takes rights from a role on every table, however they
// were granted. When it returns, no statement that begins runs by them.
func (r *Roles) RevokeEverywhere(ctx context.Context, role string, rights Rights) error {
	return ok(r.client.call(ctx, rightsRequest(adminRevoke, role, nil, rights)))
}

// List is every role and what it may do, by role and then by table.
func (r *Roles) List(ctx context.Context) ([]RoleRights, error) {
	res, err := r.client.call(ctx, adminRequest(adminListRoles, nil))
	if err != nil {
		return nil, err
	}
	if res.tag != resRows {
		return nil, unexpected("list roles")
	}
	listed := make([]RoleRights, 0, len(res.rows.rows))
	for _, row := range res.rows.rows {
		if len(row) != 3 {
			return nil, unexpected("list roles")
		}
		role, isText := row[0].(string)
		names, isList := row[2].([]any)
		if !isText || !isList {
			return nil, unexpected("list roles")
		}
		entry := RoleRights{Role: role}
		switch table := row[1].(type) {
		case string:
			entry.Table = table
		case nil:
		default:
			return nil, unexpected("list roles")
		}
		for _, name := range names {
			text, isText := name.(string)
			if !isText {
				return nil, unexpected("list roles")
			}
			right, err := ParseRights(text)
			if err != nil {
				return nil, err
			}
			entry.Rights |= right
		}
		listed = append(listed, entry)
	}
	return listed, nil
}
