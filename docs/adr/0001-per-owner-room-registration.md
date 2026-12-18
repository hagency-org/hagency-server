# Register a Matrix room in multiple projects

A room can be a child of several Spaces. A single primary key on the room
prevented administrators from registering it in a second project. The domain
migration changes that key to (room_id, project_id) while retaining the existing
composite unique constraint referenced by bindings. No rooms or bindings move.
Older servers assume one registration per room. Stop them before upgrading.

Registration still requires authority in both the Space and the room, and
the Space must list the room as a child. A joined member without room power
cannot register or pause a room. Project membership and Agent ownership are
checked independently for each binding.

Room administrators control creation policy and pause across registrations.
A later registration inherits the existing room policy and active state.
Project pauses remain local to that project. Losing membership retires only
the affected owner's bindings. Rejoining does not reactivate those bindings.

See the PostgreSQL tests in domain_room_owners_tests.rs.
