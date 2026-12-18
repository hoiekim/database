module github.com/hoiekim/database/bindings/go

go 1.22

require github.com/hoiekim/database/clients/go v0.1.10

// The client is the one beside this module in the repository.
replace github.com/hoiekim/database/clients/go => ../../clients/go
