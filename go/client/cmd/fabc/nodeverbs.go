package main

// nodeNaming is what naming a node means to a verb.
type nodeNaming int

const (
	// wishForNode: `fab NODE VERB` places a job; fabd may run it on another node past node.pin_patience_s.
	wishForNode nodeNaming = iota + 1
	// boundToNode: `fab VERB NODE` acts on that node and on no other.
	boundToNode
)

// nodeVerbs is every verb that takes a node's name, and what that name means to it. `fab NODE VERB` accepts the wishes and
// sends the caller of a bound verb to its own form. fab status, capacity and tail only read: a node there narrows a list.
var nodeVerbs = map[string]nodeNaming{
	"test": wishForNode, "build": wishForNode, "run": wishForNode,
	"jest": wishForNode, "vitest": wishForNode, "js": wishForNode,
	"maint": boundToNode, "node": boundToNode, "book": boundToNode, "gc": boundToNode, "want": boundToNode,
	"wake": boundToNode, "sleep": boundToNode, "down": boundToNode, "up": boundToNode,
}
