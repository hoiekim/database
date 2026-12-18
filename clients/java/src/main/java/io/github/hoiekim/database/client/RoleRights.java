package io.github.hoiekim.database.client;

/**
 * What a role of the database may do: one entry of {@link Roles#list()}.
 *
 * @param role the role's name
 * @param table the table the rights are on; null for the rights the role
 *     holds on every table, which every role is listed with, held or not
 * @param rights what the role may do there
 */
public record RoleRights(String role, String table, Rights rights) {}
