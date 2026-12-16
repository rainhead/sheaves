<?php

namespace KimaiPlugin\SheavesBundle\EventSubscriber;

use App\Entity\Timesheet;
use App\Entity\TimesheetMeta;
use App\Event\TimesheetCreatePreEvent;
use Symfony\Component\EventDispatcher\EventSubscriberInterface;
use Symfony\Component\Form\Extension\Core\Type\HiddenType;
use Symfony\Component\HttpFoundation\RequestStack;

/**
 * Saves the id Sheaves made for a new timesheet, sent in a request header, on the
 * timesheet itself.
 *
 * Kimai's API can't take custom fields when it creates a timesheet, only in a
 * second request afterwards. A create whose reply is lost would then leave an
 * entry with no id on it, and Sheaves could only guess which entry was its own.
 * Kimai saves a new timesheet and this event's changes in one database
 * transaction, so an entry never exists without the id it was sent with.
 */
final class CreateIdSubscriber implements EventSubscriberInterface
{
    public const HEADER = 'X-Sheaves-Create-Id';

    /** Where `ChangesController` leaves the id of a create sent in its body. */
    public const ATTRIBUTE = '_sheaves_create_id';

    /** Where `ChangesController` leaves the id of the machine that sent it. */
    public const MACHINE = '_sheaves_machine';

    /** A UUID, as Sheaves makes them. */
    public const PATTERN = '/^[0-9a-fA-F-]{32,36}$/';

    public function __construct(private readonly RequestStack $requests)
    {
    }

    public static function getSubscribedEvents(): array
    {
        return [TimesheetCreatePreEvent::class => ['onCreate', 100]];
    }

    public function onCreate(TimesheetCreatePreEvent $event): void
    {
        $timesheet = $event->getTimesheet();
        // A timesheet restarted or duplicated in Kimai's web UI starts as a copy of
        // another, custom fields included. A create id it didn't come with would
        // let Sheaves take it for an entry of its own, and the copied presence
        // describes a timer that has stopped. A new timesheet carries neither.
        foreach ([MetaFieldSubscriber::CREATE_ID, MetaFieldSubscriber::PRESENCE,
                  MetaFieldSubscriber::CHANGES, MetaFieldSubscriber::END] as $name) {
            $timesheet->getMetaField($name)?->setValue(null);
        }
        // From the changes endpoint, which carries it in the body, or from the
        // header Sheaves sends with Kimai's own create.
        $main = $this->requests->getMainRequest();
        // A create from the changes endpoint saved with an end, sent or because a
        // later timer won, records which machine set it.
        $machine = $main?->attributes->get(self::MACHINE);
        if (\is_string($machine) && $timesheet->getEnd() !== null) {
            self::setField($timesheet, MetaFieldSubscriber::END, self::endRecord($machine, $timesheet->getEnd()));
        }
        $id = $main?->attributes->get(self::ATTRIBUTE) ?? $main?->headers->get(self::HEADER);
        // Sheaves sends a UUID. Anything else is left alone rather than stored.
        if (!\is_string($id) || preg_match(self::PATTERN, $id) !== 1) {
            return;
        }
        self::setField($timesheet, MetaFieldSubscriber::CREATE_ID, strtolower($id));
    }

    /** Sets one of Sheaves' fields on `$timesheet`, making it if it isn't there. */
    public static function setField(Timesheet $timesheet, string $name, ?string $value): void
    {
        $field = $timesheet->getMetaField($name);
        if ($field === null) {
            $field = (new TimesheetMeta())
                ->setName($name)
                ->setType(HiddenType::class)
                ->setIsVisible(true);
            $timesheet->setMetaField($field);
        }
        $field->setValue($value);
    }

    /** What `sheaves_end` holds: the machine, and the end as an instant in UTC. */
    public static function endRecord(string $machine, \DateTimeInterface $end): string
    {
        $utc = \DateTimeImmutable::createFromInterface($end)->setTimezone(new \DateTimeZone('UTC'));

        return json_encode(['machine' => $machine, 'end' => $utc->format('Y-m-d\TH:i:s\Z')], \JSON_THROW_ON_ERROR);
    }
}
