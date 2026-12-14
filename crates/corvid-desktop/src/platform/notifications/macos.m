#import <AppKit/AppKit.h>
#import <UserNotifications/UserNotifications.h>
#include <stdatomic.h>
#include <stdbool.h>

extern void corvid_desktop_notification_ready(bool available);
extern void corvid_desktop_notification_activated(const char *id);

static atomic_bool stopping;

@interface CorvidDesktopNotificationDelegate : NSObject <UNUserNotificationCenterDelegate>
@end

@implementation CorvidDesktopNotificationDelegate
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))completion {
    (void)center;
    UNNotificationPresentationOptions options =
        UNNotificationPresentationOptionBanner | UNNotificationPresentationOptionList;
    if (notification.request.content.sound != nil) {
        options |= UNNotificationPresentationOptionSound;
    }
    completion(options);
}

- (void)userNotificationCenter:(UNUserNotificationCenter *)center
    didReceiveNotificationResponse:(UNNotificationResponse *)response
             withCompletionHandler:(void (^)(void))completion {
    (void)center;
    if ([response.actionIdentifier isEqualToString:UNNotificationDefaultActionIdentifier]) {
        NSString *nid = response.notification.request.content.userInfo[@"corvid-id"];
        if (!nid || nid.length == 0) {
            nid = response.notification.request.identifier;
        }
        if (nid && nid.length > 0 && !atomic_load(&stopping)) {
            corvid_desktop_notification_activated(nid.UTF8String);
        }
    }
    completion();
}
@end

static CorvidDesktopNotificationDelegate *delegate;

static bool isBundledApp(void) {
    NSString *bundleId = NSBundle.mainBundle.bundleIdentifier;
    return bundleId != nil && bundleId.length > 0;
}

void corvid_desktop_notification_start(void) {
    atomic_store(&stopping, false);
    dispatch_async(dispatch_get_main_queue(), ^{
        if (atomic_load(&stopping)) {
            return;
        }
        if (!isBundledApp()) {
            // Unbundled launches (for example, `cargo run`) cannot access
            // UNUserNotificationCenter without throwing NSInternalInconsistencyException.
            // Do not fall back to osascript.
            corvid_desktop_notification_ready(false);
            return;
        }
        bool available = false;
        @try {
            UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
            if (center) {
                delegate = [CorvidDesktopNotificationDelegate new];
                center.delegate = delegate;
                available = true;
            }
        } @catch (NSException *exception) {
            (void)exception;
            available = false;
        }
        corvid_desktop_notification_ready(available);
    });
}

void corvid_desktop_notification_send(
    const char *id_c,
    const char *title_c,
    const char *body_c,
    bool sound
) {
    if (!id_c || !title_c || !body_c) {
        return;
    }
    NSString *nid = [[NSString alloc] initWithUTF8String:id_c];
    NSString *heading = [[NSString alloc] initWithUTF8String:title_c];
    NSString *message = [[NSString alloc] initWithUTF8String:body_c];
    if (!nid || !heading || !message) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        if (atomic_load(&stopping) || !isBundledApp()) {
            return;
        }
        @try {
            UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
            if (!center) {
                return;
            }
            [center requestAuthorizationWithOptions:UNAuthorizationOptionAlert | UNAuthorizationOptionSound
                                  completionHandler:^(BOOL granted, NSError *error) {
                                      if (atomic_load(&stopping) || !granted || error) {
                                          return;
                                      }
                                      UNMutableNotificationContent *content =
                                          [UNMutableNotificationContent new];
                                      content.title = heading;
                                      content.body = message;
                                      content.userInfo = @{@"corvid-id": nid};
                                      if (sound) {
                                          content.sound = [UNNotificationSound defaultSound];
                                      }
                                      UNNotificationRequest *request =
                                          [UNNotificationRequest requestWithIdentifier:nid
                                                                               content:content
                                                                               trigger:nil];
                                      [center addNotificationRequest:request
                                               withCompletionHandler:nil];
                                  }];
        } @catch (NSException *exception) {
            (void)exception;
        }
    });
}

void corvid_desktop_notification_dismiss(const char *id_c) {
    if (!id_c) {
        return;
    }
    NSString *nid = [[NSString alloc] initWithUTF8String:id_c];
    if (!nid) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        if (atomic_load(&stopping) || !isBundledApp()) {
            return;
        }
        @try {
            UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
            if (!center) {
                return;
            }
            NSArray<NSString *> *ids = @[nid];
            [center removeDeliveredNotificationsWithIdentifiers:ids];
            [center removePendingNotificationRequestsWithIdentifiers:ids];
        } @catch (NSException *exception) {
            (void)exception;
        }
    });
}

void corvid_desktop_notification_dismiss_all(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!isBundledApp()) {
            return;
        }
        @try {
            UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
            if (!center) {
                return;
            }
            [center removeAllDeliveredNotifications];
            [center removeAllPendingNotificationRequests];
        } @catch (NSException *exception) {
            (void)exception;
        }
    });
}

void corvid_desktop_notification_stop(void) {
    atomic_store(&stopping, true);
    void (^cleanup)(void) = ^{
        if (!delegate || !isBundledApp()) {
            delegate = nil;
            return;
        }
        @try {
            UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
            if (center.delegate == delegate) {
                center.delegate = nil;
            }
        } @catch (NSException *exception) {
            (void)exception;
        }
        delegate = nil;
    };
    if ([NSThread isMainThread]) {
        cleanup();
    } else {
        dispatch_async(dispatch_get_main_queue(), cleanup);
    }
}
