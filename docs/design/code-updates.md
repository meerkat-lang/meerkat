# Design for code updates in Meerkat

For the proposed execution semantics, initialization checks, and runtime
architecture, see [Sequential code updates](sequential-code-updates.md).
That document treats an update as a sequence of steps over existing state,
separates that order from the storage order of the resulting declarations,
covers changes of a member's type and kind, and gives the design behind issues
#265 and #267.

## Syntax

The syntax for code updates should distinguish updating existing definitions
from introducing new definitions.  This expresses the intent to update and
ensures that the developer does not update a definition by accident when they
think they are adding a new definition.  The `update` keyword indicates
services and members that are updated.  One possible syntax would look like
this (example borrowed from the Requirements wiki page):

```meerkat
update s1 {
  update def y = x + 5;
}
```

## Service classes

Web clients will probably want to instantiate services defined on the server
that they connect to.  When we update the definition of the service we'd like
all instances of that service to be updated.  That suggests the idea of a
service class.  A service class is a template for instantiating services; the
most common use case is web clients, but there could be others.  Possible
syntax for service class definition and instantiation:

```meerkat
service class MyServiceClass {
  ...
}

service myService = MyServiceClass;
```

When a service class is updated, then all the services that are an instance
of that service class are updated.

The existing `service` declaration can be thought of as declaring a service
class and instantiating it to a `service` that has the same name.  In
contrast, a `service class` is not instantiated until it is done explicitly
with a separate `service` declaration like the one described above.

## Typechecking

A starting point for type checking code updates is found in
[Domingues and Seco 2015](https://docentes.fct.unl.pt/jrcs/files/rebls15.pdf).
The type checker knows about all the dependencies of a service, so if a
code update changes the interface of a service in a non-monotonic way (e.g.
by removing a member, or by changing to an incompatible type, such as from
`int` to `string`), the type checker will verify
that client code is not broken (and/or an update to the client code is
packaged with the service code update).

It should be possible to type check a code update against code in one or more
`.mkt` files, or against one or more running services.  In the latter case,
if the update passes static type checking and no other update changes the
code in between, running it produces no type errors.  This is the usual
type soundness property, extended to cover code updates.  Writing a new
function value into a var cannot break it, because the var's type bounds the
effects of every function the var may hold, and every assignment must fit
that type.  It does not
promise that the update succeeds: its migration code can still fail at run
time for reasons other than types, such as division by zero, in which case
the update aborts and changes nothing.

Note that to make this work in practice, when a variable or table's type is
changed, migration code must be written (as shown in Domingues and Seco) in
order to populate the value of the new variable/table to conform to the
new type.  Typically this migration code reads from the old variable/table
and writes to the new one, but it can read from other sources as well if
need be.  The migration code is executed as part of the code update
transaction, while code update locks are held,
and once the code update is done, the migration code is no longer needed
as all the data has been migrated.  It can be kept around for replay
purposes, if desired.

## Coordination

A design choice we might consider is how to manage code updates in a Meerkat
distributed virtual machine.  First, a simple approach for specifying updates.
Services and service classes live where they were originally defined.  In the
REPL at that node, `update` statements can be executed to update them.  If the
node imports services from other nodes, it can also execute `update` statements
on those imported services.

When Meerkat supports an import statement in the REPL accepting a URL
(Issue #95), then we can easily import any service we want to update.
For now, import by URL means importing a service that is running on some other
Meerkat node and is exposed through that URL.


Eventually, code updates will likely be limited to code that is defined in the
current Meerkat distributed virtual machine (DVM), for security reasons.
Meerkat DVMs may of course choose to extend some level of trust to each other.
We defer the design of this authorization boundary to when we design the DVM.

When an update is executed, we need to acquire a write-lock on any service
being deleted and on any members being deleted or modified.  That write-lock
will prevent any transactions from reading or writing to the locked members.
The type checker is run after locks are acquired but before applying the code
update, and if there are type errors, the locks are released, the update is
canceled, and error messages are reported to the developer.  It runs again
when the update commits, against the declarations installed by then: another
update or a new service may have committed while this one's initializers
waited, and the update installs its own declarations into theirs.
[Distributed transactions](distributed-transactions.md) proposes moving this
second check to before participants vote, under locks that keep it valid
until the commit decision (#180, #191).

## Errors due to code update races

A code update is transactional; if it succeeds, it will always preserve
the code in a working state, and if it fails, all changes are rolled back.
However, there
could be races between executing some action and code updates.  Whichever
acquires the appropriate locks will run.  If the code update runs first, some
triggered actions could be invalidated.  We need to design a mechanism to report
an error to the user in such cases, and/or for the programmer to catch any
errors that are triggered by the update and run some other compensating action.
