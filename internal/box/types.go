package box

import "context"

type Config struct {
	Name      string
	Dir       string
	Nodes     map[string]Node
	Artifacts map[string]Artifact
}

type Node struct {
	SSH     string
	Command []string
	Env     map[string]string
	Ports   []Port
}

type Artifact struct {
	File   string `yaml:"file"`
	SHA256 string `yaml:"sha256"`
}

type Port struct {
	Local  int `json:"local"`
	Remote int `json:"remote"`
}

type Machine struct {
	ID     string `json:"id"`
	Name   string `json:"name"`
	Target string `json:"target"`
	State  string `json:"state"`
	Via    bool   `json:"via"`
}

type Terminal struct {
	Address string            `json:"address"`
	State   string            `json:"state"`
	Labels  map[string]string `json:"labels"`
	Argv    []string          `json:"argv"`
	PID     int               `json:"pid"`
}

type RunSpec struct {
	On          string
	Argv        []string
	Env, Labels map[string]string
	Cwd         string
	Name        string
}

type Core interface {
	Machines(context.Context) ([]Machine, error)
	Register(context.Context, string, string) (Machine, error) // Herdr name, SSH destination
	Run(context.Context, RunSpec) (Terminal, error)
	Terminals(context.Context, map[string]string) ([]Terminal, error) // live terminals matching labels
	Get(context.Context, string) (Terminal, error)
	Kill(context.Context, string) error
	DocGet(context.Context, string, any) (uint64, error)
	DocSet(context.Context, string, uint64, any) error
	Exec(context.Context, string, []string) ([]byte, error) // on, argv; returns decoded stdout on success
	Write(context.Context, string, string, []byte) error    // on, path, full contents
}

type Forward struct {
	Node   string `json:"node"`
	Host   string `json:"host"`
	Local  int    `json:"local"`
	Remote int    `json:"remote"`
}

// Views contains the machine-local Herdr layout IDs and the requested visible tab name.
type View struct{ SpaceID, TabID, Title string }

type Runtime struct {
	Core       Core
	HCPath     string
	PrepareSSH func(context.Context, string, string) (string, error)                       // node name, target (possibly alias)
	Stage      func(context.Context, Core, Config, Node, string) ([]string, string, error) // config, node, Herdr machine name -> argv, cwd
	Publish    func(context.Context, string, []Forward) error                              // project, complete desired forwards for that project
	Titles     func(context.Context, []View) error
}

type Instance struct {
	Slot     int    `json:"slot"`
	Node     string `json:"node"`
	Terminal string `json:"terminal"`
	State    string `json:"state"`
	Ports    []Port `json:"ports"`
}
