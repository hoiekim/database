package embedded

import database "github.com/hoiekim/database/clients/go"

// ConnectorOf is what a client of the database name made here connects
// with, for a test to make a client of its own on it.
func ConnectorOf(e *Embedded, name string) (database.Connector, error) {
	db, err := e.database(name)
	if err != nil {
		return nil, err
	}
	return db.connect, nil
}
