// rclone with Google Drive as its only cloud, and only the commands the app runs.
package main

import (
	_ "github.com/rclone/rclone/backend/alias" // the tests mount a local folder with it
	_ "github.com/rclone/rclone/backend/drive"
	_ "github.com/rclone/rclone/backend/local" // the cache on disk
	"github.com/rclone/rclone/cmd"
	_ "github.com/rclone/rclone/cmd/cmount"
	_ "github.com/rclone/rclone/cmd/config"
	_ "github.com/rclone/rclone/cmd/rcd"
	_ "github.com/rclone/rclone/cmd/version"
)

func main() {
	cmd.Main()
}
