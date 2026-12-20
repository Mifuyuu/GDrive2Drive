package main

import (
	"context"

	"github.com/rclone/rclone/fs"
	"github.com/rclone/rclone/fs/rc"
	"github.com/rclone/rclone/lib/oauthutil"
	"golang.org/x/oauth2/google"
	"google.golang.org/api/drive/v3"
	"google.golang.org/api/option"
)

func init() {
	rc.Add(rc.Call{
		Path:  "gdrive2drive/account",
		Title: "Returns the email address of the account that the remote name is signed in with.",
		Fn:    account,
	})
}

// account asks Google, as rclone cannot tell for Google Drive.
func account(ctx context.Context, in rc.Params) (rc.Params, error) {
	name, err := in.GetString("name")
	if err != nil {
		return nil, err
	}
	// The client's ID and secret and the token come from the config.
	client, _, err := oauthutil.NewClient(ctx, name, fs.ConfigMap("", nil, name, nil), &oauthutil.Config{
		Scopes:      []string{drive.DriveScope},
		AuthURL:     google.Endpoint.AuthURL,
		TokenURL:    google.Endpoint.TokenURL,
		RedirectURL: oauthutil.RedirectURL,
	})
	if err != nil {
		return nil, err
	}
	service, err := drive.NewService(ctx, option.WithHTTPClient(client))
	if err != nil {
		return nil, err
	}
	about, err := service.About.Get().Fields("user(emailAddress)").Context(ctx).Do()
	if err != nil {
		return nil, err
	}
	return rc.Params{"email": about.User.EmailAddress}, nil
}
